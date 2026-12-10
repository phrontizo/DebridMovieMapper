//! How a copy came to be in the account: fetched by DMM, or added directly.

use serde::{Deserialize, Serialize};

/// How a copy came to be in the account: DMM fetched it, or somebody added it directly.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Origin {
    /// DMM fetched it for a title on a list, or replaced a copy of such a title.
    Fetched,
    /// A user added it to the debrid account without DMM, and the account mirror recorded it.
    AddedDirectly,
}
