// SPDX-License-Identifier: MIT OR Apache-2.0
//! `clipboard.readFiles` and `clipboard.writeFiles`.
//!
//! Paths read from the clipboard were chosen by the user in another program, so the document is
//! granted read access to them for its session, as to dropped files: at most [`MAX_GRANTED`] new
//! grants, only existing absolute Unicode ones, never write access. Paths the document may already
//! read (from the manifest or an earlier grant) are still returned and do not count against the
//! limit; when a path could not be granted the reply says `truncated`. With `clipboard.read`
//! substituted the stand-in clipboard is used and nothing real is read or granted.
//!
//! Writing puts on the clipboard only what the document may read, and for a cut also write. A path
//! it only has a stand-in for keeps the whole write in the stand-in clipboard.
use std::{
    fs,
    path::{Path, PathBuf},
    sync::Arc,
};

use alef_core::{
    registry::{command::Reply, context::CallContext, dispatch::Registry},
    security::{
        consent::Decision,
        permissions::{Permission, Reach},
    },
    AlefError, ErrorCode,
};
use serde::{Deserialize, Serialize};
use serde_json::json;

use super::{blocking, refuse, Pair};

/// The most new session grants one read makes; the rest is left out.
pub const MAX_GRANTED: usize = 500;

/// What a paste is meant to do with the files.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum FileOperation {
    #[default]
    Copy,
    Cut,
}

/// Files on the clipboard.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct FileList {
    pub paths: Vec<PathBuf>,
    pub operation: FileOperation,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct WriteArgs {
    operation: FileOperation,
}

/// Grants read on what is there and returns it, and whether any path was left out for lack of a
/// new grant.
fn granted(ctx: &CallContext, paths: Vec<PathBuf>) -> (Vec<String>, bool) {
    let grants = ctx.grants();
    let mut out = Vec::new();
    let mut new_grants = 0usize;
    let mut truncated = false;
    for path in paths {
        let Some(text) = path.to_str().map(str::to_owned) else {
            continue;
        };
        if !path.is_absolute() {
            continue;
        }
        let Ok(metadata) = fs::metadata(&path) else {
            continue;
        };
        let folder = metadata.is_dir();
        // Reading again must not pile up grants: skip what is open already, a folder with
        // its depths.
        let probe = if folder {
            path.join("x").join("x")
        } else {
            path.clone()
        };
        let open = ctx
            .permissions
            .check(Permission::FsRead, probe.to_str(), &grants);
        if !matches!(open, Ok(Decision::Allow)) {
            if new_grants >= MAX_GRANTED {
                truncated = true;
                continue;
            }
            if grants.grant_read(&path).is_err() {
                continue;
            }
            new_grants += 1;
        }
        out.push(text);
    }
    (out, truncated)
}

/// The paths as they go to the clipboard (a link stays a link), and whether any of them is one the
/// document has only a stand-in for.
fn allowed(
    ctx: &CallContext,
    paths: &[String],
    operation: FileOperation,
) -> Result<(Vec<PathBuf>, bool), AlefError> {
    let grants = ctx.grants();
    let permissions = &ctx.permissions;
    let mut substituted = false;
    let mut placed = Vec::with_capacity(paths.len());
    for path in paths {
        if !Path::new(path).is_absolute() {
            return Err(refuse("clipboard.writeFiles: the paths must be absolute"));
        }
        let at =
            |permission, reach| permissions.authorize_at(permission, Some(path), &grants, reach);
        let read = at(Permission::FsRead, Reach::Through)?;
        let (entry, decision) = if operation == FileOperation::Cut {
            let write = at(Permission::FsWrite, Reach::Entry)?;
            (write.path, write.decision)
        } else {
            // A grant of a single link covers what it leads to, not the link.
            let entry = at(Permission::FsRead, Reach::Entry).unwrap_or_else(|_| read.clone());
            (entry.path, entry.decision)
        };
        if read.decision == Decision::Substitute || decision == Decision::Substitute {
            substituted = true;
        } else if fs::symlink_metadata(&entry).is_err() {
            return Err(AlefError::new(
                ErrorCode::NotFound,
                "clipboard.writeFiles: no such file",
            ));
        }
        placed.push(entry);
    }
    Ok((placed, substituted))
}

pub(super) fn register(registry: &mut Registry, pair: Arc<Pair>) -> Result<(), AlefError> {
    let this = pair.clone();
    registry
        .command::<()>("clipboard.readFiles")?
        .permission(Permission::ClipboardRead, |_| None)
        .substitutes()
        .handler(move |ctx, ()| {
            let substituted = this.substituted(&ctx);
            let backend = this.pick(&ctx);
            async move {
                let files = blocking(&backend, |b| b.read_files()).await?;
                let operation = files.operation;
                let (paths, truncated) = if substituted {
                    let paths = files
                        .paths
                        .iter()
                        .filter_map(|path| path.to_str().map(str::to_owned))
                        .collect();
                    (paths, false)
                } else {
                    tokio::task::spawn_blocking(move || granted(&ctx, files.paths))
                        .await
                        .map_err(|error| {
                            AlefError::new(ErrorCode::Internal, format!("clipboard: {error}"))
                        })?
                };
                let operation = if paths.is_empty() {
                    FileOperation::Copy
                } else {
                    operation
                };
                Ok(Reply::Json(json!({
                    "paths": paths,
                    "operation": operation,
                    "truncated": truncated
                })))
            }
        })?;
    registry
        .command::<WriteArgs>("clipboard.writeFiles")?
        .handler(move |ctx, args| {
            let pair = pair.clone();
            async move {
                let body = ctx
                    .body()
                    .ok_or_else(|| refuse("clipboard.writeFiles needs the paths as the body"))?;
                let paths: Vec<String> = serde_json::from_slice(body)
                    .map_err(|_| refuse("clipboard.writeFiles: the body is not a list of paths"))?;
                if paths.is_empty() {
                    return Err(refuse("clipboard.writeFiles: there are no paths"));
                }
                let operation = args.operation;
                let (ctx, checked) = tokio::task::spawn_blocking(move || {
                    let checked = allowed(&ctx, &paths, operation);
                    (ctx, checked)
                })
                .await
                .map_err(|error| {
                    AlefError::new(ErrorCode::Internal, format!("clipboard: {error}"))
                })?;
                let (paths, substituted) = checked?;
                let backend = if substituted {
                    pair.stand_in.clone()
                } else {
                    pair.pick(&ctx)
                };
                let files = FileList { paths, operation };
                blocking(&backend, move |b| b.write_files(&files)).await?;
                Ok(Reply::Json(serde_json::Value::Null))
            }
        })
}
