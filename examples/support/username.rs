// SPDX-License-Identifier: Apache-2.0

use std::collections::hash_map::RandomState;
use std::hash::{BuildHasher, Hasher};

/// Returns `emqx-` followed by 16 random lowercase hex characters.
///
/// Uses only `std`: `RandomState` is seeded from the operating system's random source.
pub fn random() -> String {
    let n = RandomState::new().build_hasher().finish();
    format!("emqx-{n:016x}")
}
