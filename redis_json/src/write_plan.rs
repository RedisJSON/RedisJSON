/*
 * Copyright (c) 2006-Present, Redis Ltd.
 * All rights reserved.
 *
 * Licensed under your choice of (a) the Redis Source Available License 2.0
 * (RSALv2); or (b) the Server Side Public License v1 (SSPLv1); or (c) the
 * GNU Affero General Public License v3 (AGPLv3).
 */

//! Keep paths typed until the write consumes them. The final field of an
//! insertion is part of its path, so it can be moved into the writer's key.

use crate::manager::{AddUpdateInfo, SetUpdateInfo, UpdateInfo};
use json_path::json_path::{PTracker, PTrackerElement, UserPathTracker};
use std::num::NonZeroUsize;

/// The final length is the parent container's size after the proposed change.
#[derive(Clone, Copy)]
pub(crate) enum Change {
    Replace,
    Insert { final_len: usize },
    Remove { final_len: usize },
}

pub(crate) struct TypedAddUpdateInfo {
    pub path: PTracker,
    pub final_len: Option<NonZeroUsize>,
}

impl TypedAddUpdateInfo {
    /// Reuse the resolved path up to the first missing field of a new branch.
    pub(crate) fn take_branch(
        path: &mut PTracker,
        parent_depth: usize,
        final_len: Option<NonZeroUsize>,
    ) -> Self {
        let mut elements = std::mem::take(&mut path.elements);
        elements.truncate(parent_depth + 1);
        Self {
            path: PTracker { elements },
            final_len,
        }
    }

    pub(crate) fn into_concrete(mut self) -> AddUpdateInfo {
        let Some(PTrackerElement::Key(key)) = self.path.elements.pop() else {
            unreachable!("an object addition always ends in a field name");
        };
        AddUpdateInfo {
            path: self.path.to_string_path(),
            key,
        }
    }
}

pub(crate) enum TypedUpdate {
    Set(SetUpdateInfo<PTracker>),
    Add(TypedAddUpdateInfo),
    Remove { path: PTracker, final_len: usize },
}

/// One entry per match in reply order, with the original boolean if applicable.
pub(crate) type ToggleTargets = Vec<Option<(TypedUpdate, bool)>>;

impl TypedUpdate {
    pub(crate) fn path(&self) -> &[PTrackerElement] {
        match self {
            Self::Set(update) => &update.path.elements,
            Self::Add(update) => &update.path.elements,
            Self::Remove { path, .. } => &path.elements,
        }
    }

    pub(crate) fn into_path(self) -> PTracker {
        match self {
            Self::Set(update) => update.path,
            Self::Add(update) => update.path,
            Self::Remove { path, .. } => path,
        }
    }

    pub(crate) fn change(&self) -> Option<Change> {
        match self {
            Self::Set(_) => Some(Change::Replace),
            Self::Remove { final_len, .. } => Some(Change::Remove {
                final_len: *final_len,
            }),
            Self::Add(update) => Some(Change::Insert {
                final_len: update.final_len?.get(),
            }),
        }
    }

    pub(crate) fn into_concrete(self) -> UpdateInfo {
        match self {
            Self::Set(update) => UpdateInfo::SUI(SetUpdateInfo {
                path: update.path.to_string_path(),
            }),
            Self::Add(update) => UpdateInfo::AUI(update.into_concrete()),
            Self::Remove { .. } => unreachable!("SET cannot remove a field"),
        }
    }
}
