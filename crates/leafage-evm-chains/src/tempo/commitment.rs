//! Commitment state for synchronous Tempo RPC execution. Each request pins a
//! block reader. Writes and undo records live for at most that request.
use alloy::primitives::{Address, B256};
use std::{cell::RefCell, collections::HashMap, marker::PhantomData, rc::Rc};

struct Session {
    base: Box<dyn Fn(Address) -> Result<B256, String>>,
    changes: HashMap<Address, B256>,
    undo: Vec<(Address, Option<B256>)>,
}

thread_local! {
    static CURRENT: RefCell<Option<Session>> = const { RefCell::new(None) };
}

/// The executor and each multicall worker use a synchronous thread-local scope,
/// like Tempo's precompile storage context. Restore its parent even on unwind.
#[must_use]
pub struct Scope {
    previous: Option<Session>,
    thread: PhantomData<Rc<()>>,
}

pub fn enter(reader: impl Fn(Address) -> Result<B256, String> + 'static) -> Scope {
    let session = Session {
        base: Box::new(reader),
        changes: HashMap::new(),
        undo: Vec::new(),
    };
    Scope {
        previous: CURRENT.with(|current| current.replace(Some(session))),
        thread: PhantomData,
    }
}

impl Scope {
    /// Consume the current transaction's surviving field writes before restoring the outer session.
    pub fn into_changes(self) -> HashMap<Address, B256> {
        CURRENT.with_borrow_mut(|current| {
            std::mem::take(&mut current.as_mut().expect("active commitment session").changes)
        })
    }
}

impl Drop for Scope {
    fn drop(&mut self) {
        CURRENT.with(|current| current.replace(self.previous.take()));
    }
}

pub fn read(account: Address) -> Result<B256, String> {
    CURRENT.with_borrow(|current| {
        let session = current
            .as_ref()
            .ok_or("Tempo commitment state unavailable")?;
        match session.changes.get(&account) {
            Some(value) => Ok(*value),
            None => (session.base)(account),
        }
    })
}

pub fn write(account: Address, value: B256) -> Result<(), String> {
    CURRENT.with_borrow_mut(|current| {
        let session = current
            .as_mut()
            .ok_or("Tempo commitment state unavailable")?;
        let previous = session.changes.insert(account, value);
        session.undo.push((account, previous));
        Ok(())
    })
}

pub fn checkpoint() -> usize {
    CURRENT.with_borrow(|current| current.as_ref().map_or(0, |session| session.undo.len()))
}

pub fn revert(checkpoint: usize) {
    CURRENT.with_borrow_mut(|current| {
        if let Some(session) = current {
            while session.undo.len() > checkpoint {
                let (address, previous) = session.undo.pop().expect("nonempty undo log");
                match previous {
                    Some(value) => session.changes.insert(address, value),
                    None => session.changes.remove(&address),
                };
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn registration_survives_batch_revert_and_probes_are_isolated() {
        let a = Address::with_last_byte(1);
        let _outer = enter(|_| Ok(B256::ZERO));
        write(a, B256::with_last_byte(1)).unwrap();
        let batch = checkpoint();
        write(a, B256::with_last_byte(2)).unwrap();
        revert(batch);
        assert_eq!(read(a).unwrap(), B256::with_last_byte(1));
        {
            let _probe = enter(|_| Err("missing history".to_string()));
            assert_eq!(read(a).unwrap_err(), "missing history");
        }
        assert_eq!(read(a).unwrap(), B256::with_last_byte(1));
        revert(0);
        assert_eq!(read(a).unwrap(), B256::ZERO);
    }
}
