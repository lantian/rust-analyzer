//! cide: serde codecs for the def-map layer's shapes that JSON cannot express directly.
//!
//! Two families. Maps keyed by structs (`AstId`, `ErasedAstId`, `ModuleId`) serialize as
//! ordered pairs, because JSON map keys must be strings and these are not — a plain derive
//! compiles and then errors at *serialize time*, which is the worst place to find out.
//! `la_arena::Idx` has no serde of its own and a private raw field, so it round-trips
//! through its u32.

use std::hash::{BuildHasher, Hash};

use serde::{Deserialize, Serialize};

/// `HashMap`-shaped maps as `[(k, v)]`, for `#[serde(with = "crate::persist::map_as_pairs")]`.
pub mod map_as_pairs {
    use super::*;

    pub fn serialize<K, V, H, S>(
        map: &std::collections::HashMap<K, V, H>,
        serializer: S,
    ) -> Result<S::Ok, S::Error>
    where
        K: Serialize,
        V: Serialize,
        S: serde::Serializer,
    {
        serializer.collect_seq(map.iter())
    }

    pub fn deserialize<'de, K, V, H, D>(
        deserializer: D,
    ) -> Result<std::collections::HashMap<K, V, H>, D::Error>
    where
        K: Deserialize<'de> + Eq + Hash,
        V: Deserialize<'de>,
        H: BuildHasher + Default,
        D: serde::Deserializer<'de>,
    {
        Ok(Vec::<(K, V)>::deserialize(deserializer)?.into_iter().collect())
    }
}

/// `IndexMap`-shaped maps as `[(k, v)]` — order is data for an index map, and the pair list
/// preserves it exactly.
pub mod index_map_as_pairs {
    use super::*;

    pub fn serialize<K, V, H, S>(
        map: &indexmap::IndexMap<K, V, H>,
        serializer: S,
    ) -> Result<S::Ok, S::Error>
    where
        K: Serialize,
        V: Serialize,
        S: serde::Serializer,
    {
        serializer.collect_seq(map.iter())
    }

    pub fn deserialize<'de, K, V, H, D>(
        deserializer: D,
    ) -> Result<indexmap::IndexMap<K, V, H>, D::Error>
    where
        K: Deserialize<'de> + Eq + Hash,
        V: Deserialize<'de>,
        H: BuildHasher + Default,
        D: serde::Deserializer<'de>,
    {
        Ok(Vec::<(K, V)>::deserialize(deserializer)?.into_iter().collect())
    }
}

/// `la_arena::Idx<T>` as its raw u32, for `#[serde(with = "crate::persist::idx")]`.
pub mod idx {
    use super::*;

    pub fn serialize<T, S>(idx: &la_arena::Idx<T>, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        serializer.serialize_u32(idx.into_raw().into_u32())
    }

    pub fn deserialize<'de, T, D>(deserializer: D) -> Result<la_arena::Idx<T>, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let raw = u32::deserialize(deserializer)?;
        Ok(la_arena::Idx::from_raw(la_arena::RawIdx::from_u32(raw)))
    }
}
