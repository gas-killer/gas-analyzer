//! Reads of one state shared by several runs over it.

use std::collections::HashMap;
use std::sync::{Mutex, MutexGuard};

use alloy::primitives::{Address, B256, U256};
use revm::database_interface::DatabaseRef;
use revm::state::{AccountInfo, Bytecode};

/// `DB`'s reads, remembered so that runs layered over the same state fetch each account, code,
/// slot and block hash once, as a priced program and its fallback do (see
/// [`crate::GasKillerEvmSketchDefault::estimate_state_changes_gas`]). Only reads that succeed are
/// kept: a failed one is tried again by the next run that needs it.
///
/// It only reads: each run writes to its own layer over it, so one run's writes never reach
/// another.
pub(crate) struct ReadCache<DB> {
    inner: DB,
    reads: Mutex<Reads>,
}

#[derive(Default)]
struct Reads {
    accounts: HashMap<Address, Option<AccountInfo>>,
    code: HashMap<B256, Bytecode>,
    storage: HashMap<(Address, U256), U256>,
    block_hashes: HashMap<u64, B256>,
}

impl<DB> ReadCache<DB> {
    pub(crate) fn new(inner: DB) -> Self {
        Self {
            inner,
            reads: Mutex::default(),
        }
    }

    /// The reads so far. A run that panicked mid-read left only whole entries behind, so the
    /// cache stays usable.
    fn reads(&self) -> MutexGuard<'_, Reads> {
        self.reads
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

impl<DB: DatabaseRef> DatabaseRef for ReadCache<DB> {
    type Error = DB::Error;

    // The lock is never held across a read of `inner`, which may block on the network.

    fn basic_ref(&self, address: Address) -> Result<Option<AccountInfo>, Self::Error> {
        if let Some(account) = self.reads().accounts.get(&address) {
            return Ok(account.clone());
        }
        let account = self.inner.basic_ref(address)?;
        self.reads().accounts.insert(address, account.clone());
        Ok(account)
    }

    fn code_by_hash_ref(&self, code_hash: B256) -> Result<Bytecode, Self::Error> {
        if let Some(code) = self.reads().code.get(&code_hash) {
            return Ok(code.clone());
        }
        let code = self.inner.code_by_hash_ref(code_hash)?;
        self.reads().code.insert(code_hash, code.clone());
        Ok(code)
    }

    fn storage_ref(&self, address: Address, index: U256) -> Result<U256, Self::Error> {
        if let Some(value) = self.reads().storage.get(&(address, index)) {
            return Ok(*value);
        }
        let value = self.inner.storage_ref(address, index)?;
        self.reads().storage.insert((address, index), value);
        Ok(value)
    }

    fn block_hash_ref(&self, number: u64) -> Result<B256, Self::Error> {
        if let Some(hash) = self.reads().block_hashes.get(&number) {
            return Ok(*hash);
        }
        let hash = self.inner.block_hash_ref(number)?;
        self.reads().block_hashes.insert(number, hash);
        Ok(hash)
    }
}

#[cfg(test)]
mod tests {
    use std::convert::Infallible;
    use std::sync::atomic::{AtomicU32, Ordering};

    use super::*;

    /// A state that counts how often it is read.
    #[derive(Default)]
    struct Counting {
        reads: AtomicU32,
    }

    impl DatabaseRef for Counting {
        type Error = Infallible;

        fn basic_ref(&self, _: Address) -> Result<Option<AccountInfo>, Infallible> {
            self.reads.fetch_add(1, Ordering::Relaxed);
            Ok(Some(AccountInfo::default()))
        }

        fn code_by_hash_ref(&self, _: B256) -> Result<Bytecode, Infallible> {
            self.reads.fetch_add(1, Ordering::Relaxed);
            Ok(Bytecode::default())
        }

        fn storage_ref(&self, _: Address, index: U256) -> Result<U256, Infallible> {
            self.reads.fetch_add(1, Ordering::Relaxed);
            Ok(index + U256::from(1))
        }

        fn block_hash_ref(&self, _: u64) -> Result<B256, Infallible> {
            self.reads.fetch_add(1, Ordering::Relaxed);
            Ok(B256::ZERO)
        }
    }

    #[test]
    fn each_read_reaches_the_state_once() {
        let cache = ReadCache::new(Counting::default());
        for _ in 0..2 {
            cache.basic_ref(Address::ZERO).unwrap();
            cache.code_by_hash_ref(B256::ZERO).unwrap();
            assert_eq!(
                cache.storage_ref(Address::ZERO, U256::from(7)).unwrap(),
                U256::from(8)
            );
            cache.block_hash_ref(1).unwrap();
        }
        assert_eq!(cache.inner.reads.load(Ordering::Relaxed), 4);
    }

    #[test]
    fn a_layer_over_it_keeps_its_writes_to_itself() {
        use revm::database::CacheDB;
        use revm::database_interface::Database;

        let cache = std::sync::Arc::new(ReadCache::new(Counting::default()));
        let mut first = CacheDB::new(std::sync::Arc::clone(&cache));
        first
            .insert_account_storage(Address::ZERO, U256::from(7), U256::from(70))
            .unwrap();
        let mut second = CacheDB::new(std::sync::Arc::clone(&cache));
        assert_eq!(
            second.storage(Address::ZERO, U256::from(7)).unwrap(),
            U256::from(8),
            "the second run reads the state, not the first run's write"
        );
    }
}
