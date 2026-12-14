use beadroll_core::id::EventId;
use beadroll_store::{Workspace, uuid7};

/// ```no_run
/// # use beadroll_core::{json::Object, op::OpName};
/// fn made(tx: &mut beadroll_sync::Tx<'_>, data: Object) -> Result<(), beadroll_sync::Error> {
///     let id = tx.mint();
///     let _key_seed = id.id();
///     tx.emit(OpName::Create, None, data, Some(id))?;
///     Ok(())
/// }
/// ```
/// ```compile_fail,E0382
/// # use beadroll_core::{json::Object, op::OpName};
/// fn made(tx: &mut beadroll_sync::Tx<'_>, data: Object) -> Result<(), beadroll_sync::Error> {
///     let id = tx.mint();
///     tx.emit(OpName::Create, None, data.clone(), Some(id))?;
///     tx.emit(OpName::Create, None, data, Some(id))?;
///     Ok(())
/// }
/// ```
/// ```compile_fail,E0423
/// let id = beadroll_sync::Minted(beadroll_core::id::EventId::from_u128(0));
/// ```
#[derive(Debug, PartialEq, Eq)]
pub struct Minted(EventId);

impl Minted {
    pub(super) fn new(ws: &Workspace) -> Minted {
        Minted(uuid7(&ws.settings.clock))
    }

    pub(super) fn into_id(self) -> EventId {
        self.0
    }

    pub fn id(&self) -> EventId {
        self.0
    }
}
