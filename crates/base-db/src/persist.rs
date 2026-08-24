//! cide: the codecs behind the `persist(serialize = …, deserialize = …)` attributes on this
//! crate's salsa inputs.
//!
//! Each pair operates on a whole field *tuple* — that is salsa's contract for a custom
//! codec — and exists for exactly one reason: a field whose type has no serde of its own
//! (`triomphe::Arc<T>` above all; triomphe implements salsa's traits but not serde's).
//! Everything that *can* carry its own impls does, next to its definition, so these stay
//! small and the field lists below are the only places that must move when an input's
//! fields do.
//!
//! Arc sharing is deliberately not preserved: `Crate::workspace_data` is one `Arc` per
//! workspace before a save and one per crate after a restore. `CrateWorkspaceData` is a
//! target triple and a toolchain version — duplicating it per crate costs kilobytes, while
//! preserving identity would need an interning pass that can be added behind these same
//! two function names if it ever shows up in a profile.

use serde::{Deserialize, Serialize};
use triomphe::Arc;
use vfs::FileId;

use crate::input::{BuiltCrateData, ExtraCrateData, SourceRoot, SourceRootId};
use crate::{Crate, CrateWorkspaceData, Env};

/// `triomphe::Arc<T>` as a plain `T`, for `#[serde(with = "crate::persist::arc")]`.
pub mod arc {
    use serde::{Deserialize, Serialize};

    pub fn serialize<T, S>(arc: &triomphe::Arc<T>, serializer: S) -> Result<S::Ok, S::Error>
    where
        T: Serialize,
        S: serde::Serializer,
    {
        T::serialize(arc, serializer)
    }

    pub fn deserialize<'de, T, D>(deserializer: D) -> Result<triomphe::Arc<T>, D::Error>
    where
        T: Deserialize<'de>,
        D: serde::Deserializer<'de>,
    {
        T::deserialize(deserializer).map(triomphe::Arc::new)
    }
}

// --- FileText: (text, file_id) ------------------------------------------------------------

pub fn serialize_file_text<S: serde::Serializer>(
    fields: &(Arc<str>, FileId),
    serializer: S,
) -> Result<S::Ok, S::Error> {
    (&*fields.0, fields.1).serialize(serializer)
}

pub fn deserialize_file_text<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<(Arc<str>, FileId), D::Error> {
    let (text, file_id) = <(String, FileId)>::deserialize(deserializer)?;
    Ok((Arc::from(&*text), file_id))
}

// --- SourceRootInput: (source_root, source_root_id) ---------------------------------------

pub fn serialize_source_root_input<S: serde::Serializer>(
    fields: &(Arc<SourceRoot>, SourceRootId),
    serializer: S,
) -> Result<S::Ok, S::Error> {
    (&*fields.0, fields.1).serialize(serializer)
}

pub fn deserialize_source_root_input<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<(Arc<SourceRoot>, SourceRootId), D::Error> {
    let (source_root, id) = <(SourceRoot, SourceRootId)>::deserialize(deserializer)?;
    Ok((Arc::new(source_root), id))
}

// --- Crate: (data, extra_data, workspace_data, cfg_options, env) ---------------------------

type CrateFields =
    (BuiltCrateData, ExtraCrateData, Arc<CrateWorkspaceData>, cfg::CfgOptions, Env);

pub fn serialize_crate<S: serde::Serializer>(
    fields: &CrateFields,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    (&fields.0, &fields.1, &*fields.2, &fields.3, &fields.4).serialize(serializer)
}

pub fn deserialize_crate<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<CrateFields, D::Error> {
    let (data, extra, workspace_data, cfg_options, env) = <(
        BuiltCrateData,
        ExtraCrateData,
        CrateWorkspaceData,
        cfg::CfgOptions,
        Env,
    )>::deserialize(deserializer)?;
    Ok((data, extra, Arc::new(workspace_data), cfg_options, env))
}

// --- AllCrates: (crates,) ------------------------------------------------------------------

pub fn serialize_all_crates<S: serde::Serializer>(
    fields: &(std::sync::Arc<[Crate]>,),
    serializer: S,
) -> Result<S::Ok, S::Error> {
    // The handles serialize as raw salsa ids — valid because `Crate` is itself `persist`,
    // so the ids in this list are exactly the ids the `Crate` ingredient restores.
    (&*fields.0,).serialize(serializer)
}

pub fn deserialize_all_crates<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<(std::sync::Arc<[Crate]>,), D::Error> {
    let (crates,) = <(Vec<Crate>,)>::deserialize(deserializer)?;
    Ok((std::sync::Arc::from(crates),))
}
