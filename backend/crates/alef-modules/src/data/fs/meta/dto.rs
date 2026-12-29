// SPDX-License-Identifier: MIT OR Apache-2.0
//! What `fs` tells about a file or a folder.
use serde::Serialize;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ts_rs::TS)]
#[serde(rename_all = "lowercase")]
#[ts(export, export_to = "modules.ts")]
pub enum FileKind {
    File,
    Dir,
    Symlink,
    Other,
}

/// `fs.stat` and `fs.lstat`.
#[derive(Debug, Clone, PartialEq, Serialize, ts_rs::TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "modules.ts")]
pub struct FileStat {
    pub kind: FileKind,
    /// Bytes; 0 for a folder.
    #[ts(type = "number")]
    pub size: u64,
    /// Milliseconds since the Unix epoch; absent where the file system keeps no such time.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub modified: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub accessed: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub created: Option<f64>,
    pub readonly: bool,
}

/// One entry of `fs.readDir`: the entry itself, a link is not followed.
#[derive(Debug, Clone, PartialEq, Serialize, ts_rs::TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "modules.ts")]
pub struct DirEntry {
    pub name: String,
    /// The path of the entry as the application names it.
    pub path: String,
    pub kind: FileKind,
    #[ts(type = "number")]
    pub size: u64,
    /// Milliseconds since the Unix epoch; absent where the file system keeps no such time.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub modified: Option<f64>,
    /// The desktop hides it: the attribute of Windows and macOS, the leading dot outside Windows.
    pub hidden: bool,
    pub readonly: bool,
}

/// One thing `fs.search` found.
#[derive(Debug, Clone, PartialEq, Serialize, ts_rs::TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "modules.ts")]
pub struct SearchHit {
    pub entry: DirEntry,
    /// The number of the matching line, from 1; only when the content was searched.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub line: Option<u32>,
    /// The part of that line around the match.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub text: Option<String>,
}

/// One frame of the stream of `fs.search`: what was found since the last one, and how far it is.
#[derive(Debug, Clone, PartialEq, Serialize, ts_rs::TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "modules.ts")]
pub struct SearchFrame {
    pub hits: Vec<SearchHit>,
    /// Entries looked at since the search began.
    #[ts(type = "number")]
    pub scanned: u64,
    /// Folders and files that could not be looked into.
    #[ts(type = "number")]
    pub skipped: u64,
    /// The search ended at its limit: there may be more.
    pub truncated: bool,
}

/// How far `fs.copy` or `fs.rename` to another disk is.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, ts_rs::TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "modules.ts")]
pub struct TransferProgress {
    #[ts(type = "number")]
    pub bytes: u64,
    #[ts(type = "number")]
    pub total_bytes: u64,
    /// Files and links; folders are not counted.
    #[ts(type = "number")]
    pub files: u64,
    #[ts(type = "number")]
    pub total_files: u64,
}

/// What happened to a path `fs.watch` watches.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ts_rs::TS)]
#[serde(rename_all = "lowercase")]
#[ts(export, export_to = "modules.ts")]
pub enum WatchKind {
    Create,
    Modify,
    Remove,
    /// `path` is the old name, `to` the new one when the system tells it.
    Rename,
    /// Events were lost: look at the folder again.
    Overflow,
    /// Metadata changed: permissions, times or attributes; not the content.
    Attrib,
}

/// One frame of the stream of `fs.watch`.
#[derive(Debug, Clone, PartialEq, Serialize, ts_rs::TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "modules.ts")]
pub struct WatchEvent {
    pub kind: WatchKind,
    /// The path as the application names it.
    pub path: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub to: Option<String>,
}

/// What kind of volume a mount is, as far as the system tells.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ts_rs::TS)]
#[serde(rename_all = "lowercase")]
#[ts(export, export_to = "modules.ts")]
pub enum VolumeKind {
    Fixed,
    Removable,
    Network,
    Optical,
    Ram,
    Unknown,
}

/// One mounted volume, as far as the system tells about it.
#[derive(Debug, Clone, PartialEq, Serialize, ts_rs::TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "modules.ts")]
pub struct Volume {
    /// The mount point, as the platform spells it.
    pub root: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub label: Option<String>,
    pub kind: VolumeKind,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub file_system: Option<String>,
    /// Bytes of the whole volume.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    #[ts(type = "number")]
    pub total: Option<u64>,
    /// Bytes still free for the user of this process.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    #[ts(type = "number")]
    pub free: Option<u64>,
    pub read_only: bool,
}

/// What happened to the volumes of the machine.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ts_rs::TS)]
#[serde(rename_all = "lowercase")]
#[ts(export, export_to = "modules.ts")]
pub enum VolumeEventKind {
    Mount,
    Unmount,
    Change,
}

/// One frame of the stream of `fs.watchVolumes`.
#[derive(Debug, Clone, PartialEq, Serialize, ts_rs::TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "modules.ts")]
pub struct VolumeEvent {
    pub r#type: VolumeEventKind,
    pub volume: Volume,
}
