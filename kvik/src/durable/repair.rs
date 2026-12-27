//! Self-repair wired into the store: damaged local files and the engine's closing of losses (repair design 2.4,
//! 2.5, A1.3, A1.4).

pub(crate) mod copy;
pub(crate) mod driver;
pub(crate) mod rebuild;
pub(crate) mod segment;
pub(crate) mod swap_file;
pub(crate) mod turn;
