use beadroll_store::{Workspace, uuid7};

/// ```no_run
/// # use beadroll_core::{json::Object, op::OpName};
/// fn made(tx: &mut beadroll_sync::Tx<'_>, data: Object) -> Result<(), beadroll_sync::Error> {
///     let id = tx.mint();
///     let _key_seed = id.as_str().to_owned();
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
/// let id = beadroll_sync::Minted("0190a8a2-5e9a-7000-8000-000000000000".to_owned());
/// ```
#[derive(Debug, PartialEq, Eq)]
pub struct Minted(pub(super) String);

impl Minted {
    pub(super) fn new(ws: &Workspace) -> Minted {
        Minted(uuid7(&ws.settings.clock))
    }

    pub(super) fn into_id(self) -> String {
        self.0
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}
