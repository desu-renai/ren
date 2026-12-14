//! Windows applications: the app list a generation carries (winget, the
//! Microsoft Store, Scoop and pinned installers), installed with `apply` and
//! compared with what is on the machine with `drift`.

pub mod apply;
pub mod drift;
pub mod inventory;
pub mod manifest;
pub mod sys;
