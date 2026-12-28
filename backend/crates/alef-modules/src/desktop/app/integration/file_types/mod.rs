// SPDX-License-Identifier: MIT OR Apache-2.0
//! File types of an application: permission-gated registration, so that a double click on a file
//! starts the application with the file as the value of one of its options. An extension that
//! another program handles is never taken over.
#[cfg(any(target_os = "linux", test))]
mod linux;
#[cfg(windows)]
mod windows;

use std::{
    collections::{BTreeSet, VecDeque},
    fmt::Debug,
    path::PathBuf,
    sync::{Arc, Mutex},
};

use alef_core::{
    registry::dispatch::Registry,
    security::{consent::Decision, manifest::FileType, permissions::Permission},
    AlefError, ErrorCode,
};

use crate::ModuleContext;

/// What `alef run` starts the application by.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Source {
    /// The id of an application installed with `alef install`.
    Installed(String),
    /// A package file or a development folder.
    Path(PathBuf),
}

/// What is asked of a set of file types.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileTypeAction {
    Register,
    Unregister,
    /// Whether all of them open this application, started as it is now.
    Query,
}

/// Synchronous object-safe backend; commands await its work on a blocking worker.
pub trait FileTypeBackend: Send + Sync + Debug {
    /// Does `action` with the types of application `id`. The answer is that of `Query`; after the
    /// other actions it says whether the types are registered now.
    fn apply(
        &self,
        id: &str,
        source: Option<&Source>,
        types: &[FileType],
        action: FileTypeAction,
    ) -> Result<bool, AlefError>;
}

/// A recorded call: what was asked and the extensions it was asked for.
pub type FileTypeCall = (FileTypeAction, Vec<String>);

#[derive(Debug, Default)]
struct Memory {
    calls: VecDeque<FileTypeCall>,
    registered: BTreeSet<(String, String)>,
}

/// The spy of the tests and the stand-in of a substituted right: it never touches the system.
#[derive(Debug, Default)]
pub struct MemoryFileTypes(Mutex<Memory>);

impl MemoryFileTypes {
    /// The calls so far, oldest first; at most the last 256.
    pub fn calls(&self) -> Vec<FileTypeCall> {
        let memory = self.0.lock().unwrap_or_else(|e| e.into_inner());
        memory.calls.iter().cloned().collect()
    }
}

impl FileTypeBackend for MemoryFileTypes {
    fn apply(
        &self,
        id: &str,
        _source: Option<&Source>,
        types: &[FileType],
        action: FileTypeAction,
    ) -> Result<bool, AlefError> {
        let mut memory = self.0.lock().unwrap_or_else(|e| e.into_inner());
        if memory.calls.len() == 256 {
            memory.calls.pop_front();
        }
        let extensions = types.iter().map(|one| one.extension.clone()).collect();
        memory.calls.push_back((action, extensions));
        let mut all = true;
        for one in types {
            let key = (id.to_owned(), one.extension.clone());
            match action {
                FileTypeAction::Register => {
                    memory.registered.insert(key);
                }
                FileTypeAction::Unregister => {
                    memory.registered.remove(&key);
                    all = false;
                }
                FileTypeAction::Query => all &= memory.registered.contains(&key),
            }
        }
        Ok(all)
    }
}

/// Everything a registration of this application is made of.
#[derive(Debug)]
struct Association {
    /// `alef-<hex of the id>`: what every name the application registers begins with.
    name: String,
    exe: PathBuf,
    /// The target of `alef run`; absent when only a removal is asked.
    target: Option<String>,
}

impl Association {
    fn resolve(id: &str, source: Option<&Source>) -> Result<Self, AlefError> {
        let name = super::safe_id(id)?;
        let exe = std::env::current_exe()
            .and_then(|exe| exe.canonicalize())
            .map_err(super::unavailable)?;
        #[cfg(windows)]
        let exe = super::shell_path(&exe)?;
        let target = match source {
            None => None,
            Some(Source::Installed(id)) => Some(super::text(id)?.to_owned()),
            Some(Source::Path(path)) => {
                let path = path.canonicalize().map_err(super::unavailable)?;
                #[cfg(windows)]
                let path = super::shell_path(&path)?;
                Some(super::path_text(&path)?.to_owned())
            }
        };
        Ok(Self { name, exe, target })
    }

    /// The program and its arguments before the file that is opened.
    #[cfg(any(windows, target_os = "linux", test))]
    fn command(&self, option: &str) -> Result<[String; 6], AlefError> {
        let target = self
            .target
            .as_deref()
            .ok_or_else(|| super::unavailable("the application has nothing to be started by"))?;
        Ok([
            super::path_text(&self.exe)?.to_owned(),
            "--from-shell".to_owned(),
            "run".to_owned(),
            target.to_owned(),
            "--".to_owned(),
            format!("--{option}"),
        ])
    }
}

/// The real registrations in the settings of the user.
#[derive(Debug, Default)]
pub struct SystemFileTypes {
    serial: Mutex<()>,
}

impl FileTypeBackend for SystemFileTypes {
    fn apply(
        &self,
        id: &str,
        source: Option<&Source>,
        types: &[FileType],
        action: FileTypeAction,
    ) -> Result<bool, AlefError> {
        let _guard = self
            .serial
            .lock()
            .map_err(|_| super::unavailable("file types lock poisoned"))?;
        let association = Association::resolve(id, source)?;
        #[cfg(windows)]
        {
            windows::apply(&association, types, action)
        }
        #[cfg(target_os = "linux")]
        {
            linux::apply(&association, types, action)
        }
        #[cfg(not(any(windows, target_os = "linux")))]
        {
            let _ = (
                association.name,
                association.exe,
                association.target,
                types,
                action,
            );
            Err(super::unavailable(
                "file types require an application bundle on macOS; unsupported elsewhere",
            ))
        }
    }
}

/// `app.registerFileTypes`, `app.unregisterFileTypes` and `app.fileTypesRegistered`.
pub(in crate::desktop::app) fn register(
    registry: &mut Registry,
    context: &ModuleContext,
) -> Result<(), AlefError> {
    let substitute: Arc<dyn FileTypeBackend> = Arc::new(MemoryFileTypes::default());
    for (command, action) in [
        ("app.registerFileTypes", FileTypeAction::Register),
        ("app.unregisterFileTypes", FileTypeAction::Unregister),
        ("app.fileTypesRegistered", FileTypeAction::Query),
    ] {
        let real = context.backends.file_types.clone();
        let substitute = substitute.clone();
        let id = context.app.id.clone();
        let source = context.source.clone();
        let types = context.file_types.clone();
        registry
            .command::<serde_json::Value>(command)?
            .handler(move |ctx, args| {
                let (real, substitute, id, source, types) = (
                    real.clone(),
                    substitute.clone(),
                    id.clone(),
                    source.clone(),
                    types.clone(),
                );
                async move {
                    if types.is_empty() {
                        return Err(AlefError::new(
                            ErrorCode::PermissionDenied,
                            "no declared file types",
                        ));
                    }
                    // The whole batch is checked before either backend is called; a substituted
                    // type never reaches the system.
                    let mut allowed = Vec::new();
                    let mut diverted = Vec::new();
                    for one in types {
                        match ctx.permissions.check(
                            Permission::AppFileTypes,
                            Some(&one.extension),
                            &ctx.grants(),
                        )? {
                            Decision::Allow => allowed.push(one),
                            Decision::Substitute | Decision::Deny => diverted.push(one),
                        }
                    }
                    if !args.is_null() && !args.as_object().is_some_and(|map| map.is_empty()) {
                        return Err(AlefError::new(
                            ErrorCode::InvalidArgument,
                            "file type commands take no arguments",
                        ));
                    }
                    if !allowed.is_empty()
                        && source.is_none()
                        && action != FileTypeAction::Unregister
                    {
                        return Err(AlefError::new(
                            ErrorCode::NotAvailable,
                            "this run has nothing a file type could start",
                        ));
                    }
                    let registered = tokio::task::spawn_blocking(move || {
                        let mut all = true;
                        if !diverted.is_empty() {
                            all &= substitute.apply(&id, source.as_ref(), &diverted, action)?;
                        }
                        if !allowed.is_empty() {
                            all &= real.apply(&id, source.as_ref(), &allowed, action)?;
                        }
                        Ok::<_, AlefError>(all)
                    })
                    .await
                    .map_err(|e| {
                        AlefError::new(ErrorCode::Internal, format!("file type task: {e}"))
                    })??;
                    match action {
                        FileTypeAction::Query => crate::json(&registered),
                        _ => crate::json(&()),
                    }
                }
            })?;
    }
    Ok(())
}
