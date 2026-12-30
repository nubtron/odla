//! For the extensions of a fork. odla itself leaves this directory as it is, so
//! that what a fork adds here does not conflict when it gets the changes of odla.
//!
//! Put each in a module of its own here, and list it like those of `BUILT_IN`:
//! `mod mine;` and `(mine::NAME, mine::load)`.

use super::Load;

pub(super) const LOCAL: &[(&str, Load)] = &[];

/// Terminal adapters registered by a fork, checked before the built-in adapters.
pub(super) const TERMINAL_WORKSPACES: &[(&str, super::terminal::Detect)] = &[];
