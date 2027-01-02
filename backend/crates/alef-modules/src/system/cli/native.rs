// SPDX-License-Identifier: MIT OR Apache-2.0
//! Native Windows child: preserve the exact primary thread and poll the owned process handle.
use super::{spawn::Pipes, tree::Killer};
use alef_core::AlefError;
use std::{
    collections::BTreeMap,
    ffi::{OsStr, OsString},
    os::windows::{
        ffi::OsStrExt,
        io::{AsHandle, AsRawHandle, FromRawHandle, OwnedHandle},
    },
    path::{Path, PathBuf},
    time::Duration,
};
use windows_sys::Win32::{
    Foundation::*,
    Storage::FileSystem::*,
    System::{Console::GetConsoleWindow, Pipes::CreatePipe, Threading::*},
};

static SPAWN_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Pipes stay non-inheritable until `CreateProcessW` runs under `SPAWN_LOCK`; this guard makes
/// exactly the three stdio ends inheritable and clears the flag again when dropped.
struct InheritGuard([HANDLE; 3]);
impl InheritGuard {
    fn new(handles: [HANDLE; 3]) -> Result<Self, AlefError> {
        for h in handles {
            // SAFETY: caller owns valid handles.
            if unsafe { SetHandleInformation(h, HANDLE_FLAG_INHERIT, HANDLE_FLAG_INHERIT) } == 0 {
                return Err(std::io::Error::last_os_error().into());
            }
        }
        Ok(Self(handles))
    }
}
impl Drop for InheritGuard {
    fn drop(&mut self) {
        for h in self.0 {
            // SAFETY: handles remain owned by spawn() for the duration of the guard.
            unsafe {
                SetHandleInformation(h, HANDLE_FLAG_INHERIT, 0);
            }
        }
    }
}

/// Adds `CREATE_NO_WINDOW` only when the caller has no console to hand the child.
fn process_creation_flags(has_console: bool) -> u32 {
    let mut flags =
        CREATE_SUSPENDED | CREATE_UNICODE_ENVIRONMENT | EXTENDED_STARTUPINFO_PRESENT;
    if !has_console {
        flags |= CREATE_NO_WINDOW;
    }
    flags
}

/// Doubles the poll interval up to a 50 ms cap.
pub(super) fn next_poll_delay(current: Duration) -> Duration {
    (current * 2).min(Duration::from_millis(50))
}

pub(crate) struct Child {
    process: OwnedHandle,
    pid: u32,
    pub stdin: Option<tokio::process::ChildStdin>,
    pub stdout: Option<tokio::process::ChildStdout>,
    pub stderr: Option<tokio::process::ChildStderr>,
    killer: Killer,
    status: Option<std::process::ExitStatus>,
}
impl Child {
    pub fn id(&self) -> Option<u32> {
        Some(self.pid)
    }
    pub async fn wait(&mut self) -> std::io::Result<std::process::ExitStatus> {
        use std::os::windows::process::ExitStatusExt;
        if let Some(status) = self.status {
            return Ok(status);
        }
        // SAFETY: the owned handle is valid; cloning it yields an independent handle to the
        // same process object.
        let handle = self.process.as_handle().try_clone_to_owned()?;
        let (tx, rx) = tokio::sync::oneshot::channel();
        tokio::task::spawn_blocking(move || {
            let raw = handle.as_raw_handle();
            // SAFETY: the cloned handle keeps the process object alive during the wait.
            if unsafe { WaitForSingleObject(raw, INFINITE) } != WAIT_OBJECT_0 {
                let _ = tx.send(Err(std::io::Error::last_os_error()));
                return;
            }
            let mut code = 0;
            // SAFETY: exited process and valid output pointer.
            if unsafe { GetExitCodeProcess(raw, &mut code) } == 0 {
                let _ = tx.send(Err(std::io::Error::last_os_error()));
                return;
            }
            let _ = tx.send(Ok(code));
        });
        let code = rx
            .await
            .map_err(|_| std::io::Error::other("wait task cancelled"))??;
        let status = std::process::ExitStatus::from_raw(code);
        self.status = Some(status);
        Ok(status)
    }
    pub async fn kill(&mut self) -> std::io::Result<()> {
        self.killer.kill();
        self.wait().await.map(|_| ())
    }
}
impl Drop for Child {
    fn drop(&mut self) {
        self.killer.kill();
    }
}
pub(super) fn wide(s: &OsStr) -> Result<Vec<u16>, AlefError> {
    let mut value: Vec<u16> = s.encode_wide().collect();
    if value.contains(&0) {
        return Err(super::invalid("NUL in argument"));
    }
    value.push(0);
    Ok(value)
}
/// Quotes one argument for the C runtime parser the child's startup uses.
pub(super) fn quote(s: &OsStr) -> String {
    let mut out = String::from("\"");
    let mut slashes = 0;
    for c in s.to_string_lossy().chars() {
        if c == '\\' {
            slashes += 1;
            continue;
        }
        out.extend(std::iter::repeat_n(
            '\\',
            if c == '"' { slashes * 2 + 1 } else { slashes },
        ));
        slashes = 0;
        out.push(c);
    }
    out.extend(std::iter::repeat_n('\\', slashes * 2));
    out.push('"');
    out
}
/// Builds the sorted, double-NUL-terminated environment block: the inherited environment filtered
/// by `remove_prefixes`, overlaid with `env` and then `extra`. Keys are compared case-insensitively
/// as Windows does, but the original `OsString` spelling of inherited entries is preserved so
/// unpaired surrogates survive.
pub(super) fn environment_block(
    env: &[(String, String)],
    remove_prefixes: &[&str],
    extra: &[(String, String)],
) -> Result<Vec<u16>, AlefError> {
    let mut pairs: BTreeMap<String, (OsString, OsString)> = std::env::vars_os()
        .filter(|(k, _)| {
            let key = k.to_string_lossy().to_uppercase();
            !remove_prefixes.iter().any(|prefix| key.starts_with(prefix))
        })
        .map(|(k, v)| (k.to_string_lossy().to_uppercase(), (k, v)))
        .collect();
    for (k, v) in env {
        pairs.insert(k.to_uppercase(), (k.into(), v.into()));
    }
    for (k, v) in extra {
        pairs.insert(k.to_uppercase(), (k.into(), v.into()));
    }
    let mut environment = Vec::new();
    for (_, (mut k, v)) in pairs {
        k.push("=");
        k.push(v);
        environment.extend(wide(&k)?);
    }
    environment.push(0);
    Ok(environment)
}
fn pipe(input: bool, piped: bool) -> Result<(OwnedHandle, Option<OwnedHandle>), AlefError> {
    // SAFETY: zeroed SECURITY_ATTRIBUTES is valid and size is set before use.
    let mut security: windows_sys::Win32::Security::SECURITY_ATTRIBUTES =
        unsafe { std::mem::zeroed() };
    security.nLength = std::mem::size_of_val(&security) as u32;
    security.bInheritHandle = 0;
    if !piped {
        let name = wide(OsStr::new("NUL"))?;
        // SAFETY: terminated device path, valid security pointer, synchronous open.
        let h = unsafe {
            CreateFileW(
                name.as_ptr(),
                if input { GENERIC_READ } else { GENERIC_WRITE },
                FILE_SHARE_READ | FILE_SHARE_WRITE,
                &security,
                OPEN_EXISTING,
                0,
                std::ptr::null_mut(),
            )
        };
        if h == INVALID_HANDLE_VALUE {
            return Err(std::io::Error::last_os_error().into());
        }
        // SAFETY: successful open transfers unique ownership.
        return Ok((unsafe { OwnedHandle::from_raw_handle(h) }, None));
    }
    let (mut r, mut w) = (std::ptr::null_mut(), std::ptr::null_mut());
    // SAFETY: valid output pointers and inheritable security attributes.
    if unsafe { CreatePipe(&mut r, &mut w, &security, 65536) } == 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    // SAFETY: distinct successful pipe handles transfer unique ownership.
    let (r, w) = unsafe {
        (
            OwnedHandle::from_raw_handle(r),
            OwnedHandle::from_raw_handle(w),
        )
    };
    // Neither end is inheritable here; `InheritGuard` opts the three stdio ends in only around
    // `CreateProcessW` so the parent endpoint can never be inherited and hold EOF open.
    let (child, parent) = if input { (r, w) } else { (w, r) };
    Ok((child, Some(parent)))
}
/// One `PROC_THREAD_ATTRIBUTE_LIST` slot, shared by the native child and the pseudo console.
pub(super) struct AttributeList {
    initialized: bool,
    data: Vec<usize>,
}
impl AttributeList {
    /// # Safety
    ///
    /// `value` and `size` must be what `UpdateProcThreadAttribute` asks for the chosen attribute:
    /// for a list of handles `size` readable bytes that stay valid and unchanged for as long as
    /// the returned list lives, for a pseudo console the handle itself, passed by value.
    pub(super) unsafe fn new(
        attribute: usize,
        value: *const core::ffi::c_void,
        size: usize,
    ) -> Result<Self, AlefError> {
        let mut needed = 0;
        // SAFETY: size query only, valid output pointer.
        unsafe {
            InitializeProcThreadAttributeList(std::ptr::null_mut(), 1, 0, &mut needed);
        }
        let mut this = Self {
            initialized: false,
            data: vec![0; needed.div_ceil(std::mem::size_of::<usize>())],
        };
        // SAFETY: aligned buffer covers queried byte size.
        if unsafe { InitializeProcThreadAttributeList(this.ptr(), 1, 0, &mut needed) } == 0 {
            return Err(std::io::Error::last_os_error().into());
        }
        this.initialized = true;
        // SAFETY: initialized one-slot list; the caller guarantees `value` holds `size` valid bytes.
        if unsafe {
            UpdateProcThreadAttribute(
                this.ptr(),
                0,
                attribute,
                value,
                size,
                std::ptr::null_mut(),
                std::ptr::null(),
            )
        } == 0
        {
            return Err(std::io::Error::last_os_error().into());
        }
        Ok(this)
    }
    pub(super) fn ptr(&mut self) -> LPPROC_THREAD_ATTRIBUTE_LIST {
        self.data.as_mut_ptr().cast()
    }
}
impl Drop for AttributeList {
    fn drop(&mut self) {
        if self.initialized {
            // SAFETY: successfully initialized list remains allocated.
            unsafe {
                DeleteProcThreadAttributeList(self.ptr());
            }
        }
    }
}

/// Whether the program is a batch script Windows must run through `cmd.exe`.
pub(super) fn is_batch_file(path: &Path) -> bool {
    path.extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("cmd") || ext.eq_ignore_ascii_case("bat"))
}

/// The `cmd.exe` that runs batch scripts: the trusted System32 copy first, then `PATH`.
fn command_prompt() -> Result<PathBuf, AlefError> {
    if let Some(cmd) = std::env::var_os("SystemRoot")
        .map(|root| PathBuf::from(root).join("System32").join("cmd.exe"))
        .filter(|path| path.is_file())
    {
        return Ok(cmd);
    }
    super::tree::resolve(
        "cmd.exe",
        std::env::var_os("PATH").as_deref(),
        std::env::var_os("PATHEXT").as_deref(),
    )
    .ok_or_else(|| AlefError::new(alef_core::ErrorCode::NotFound, "cmd.exe not found"))
}

/// Appends one argument inside the quoted command string `cmd.exe /c` receives, escaping it so
/// batch metacharacters and `%VAR%` expansion cannot change what the script is handed.
fn append_bat_arg(cmd: &mut Vec<u16>, arg: &str) -> Result<(), AlefError> {
    if arg.contains(['\r', '\n']) {
        return Err(super::invalid(
            "batch file arguments cannot contain line breaks",
        ));
    }
    if arg.contains('\0') {
        return Err(super::invalid("NUL in argument"));
    }
    // An empty argument or one ending in a backslash needs quotes or it would vanish or escape
    // the closing quote; anything outside alphanumerics and the safe symbols does too.
    let mut quote = arg.is_empty() || arg.ends_with('\\');
    if !quote {
        const UNQUOTED: &str = r"#$*+-./:?@\_";
        for c in arg.chars() {
            if (c.is_ascii() && !(c.is_ascii_alphanumeric() || UNQUOTED.contains(c)))
                || c.is_control()
            {
                quote = true;
                break;
            }
        }
    }
    if quote {
        cmd.push(b'"' as u16);
    }
    // A run of backslashes is only special before a quote; a quote is escaped by doubling it.
    let mut backslashes = 0usize;
    for x in arg.encode_utf16() {
        if x == b'\\' as u16 {
            backslashes += 1;
        } else {
            if x == b'"' as u16 {
                // The run is already in the buffer, add another so the doubling is even.
                cmd.extend(std::iter::repeat_n(b'\\' as u16, backslashes));
                cmd.push(b'"' as u16);
            } else if x == b'%' as u16 {
                // `%%cd:~,%` expands to nothing, distracting cmd.exe from `%VAR%` expansion.
                cmd.extend_from_slice(&[
                    b'%' as u16,
                    b'%' as u16,
                    b'c' as u16,
                    b'd' as u16,
                    b':' as u16,
                    b'~' as u16,
                    b',' as u16,
                ]);
            }
            backslashes = 0;
        }
        cmd.push(x);
    }
    if quote {
        // A trailing run would otherwise escape the closing quote.
        cmd.extend(std::iter::repeat_n(b'\\' as u16, backslashes));
        cmd.push(b'"' as u16);
    }
    Ok(())
}

/// The executable and fully quoted, terminated command line for a batch script. The script name
/// sits inside a doubled quote pair so `cmd.exe` strips exactly one layer under `/s`.
fn make_bat_command_line(script: &Path, args: &[String]) -> Result<(PathBuf, Vec<u16>), AlefError> {
    let script_wide = wide(script.as_os_str())?;
    let script_units = &script_wide[..script_wide.len() - 1];
    // Windows names cannot contain `"` or end with `\`; either would escape cmd.exe's quoting.
    if script_units.contains(&(b'"' as u16)) || script_units.last() == Some(&(b'\\' as u16)) {
        return Err(super::invalid("batch file path cannot be passed safely"));
    }
    let cmd_exe = command_prompt()?;
    let mut cmd: Vec<u16> = Vec::new();
    cmd.extend(quote(cmd_exe.as_os_str()).encode_utf16());
    // `/e:ON` keeps the command extensions the `%` escape relies on.
    cmd.extend(" /e:ON /v:OFF /d /s /c \"".encode_utf16());
    cmd.push(b'"' as u16);
    cmd.extend_from_slice(script_units);
    cmd.push(b'"' as u16);
    for arg in args {
        cmd.push(b' ' as u16);
        append_bat_arg(&mut cmd, arg)?;
    }
    cmd.push(b'"' as u16);
    cmd.push(0);
    Ok((cmd_exe, cmd))
}
pub(crate) fn spawn(
    program: &Path,
    args: &[String],
    cwd: &Path,
    env: &[(String, String)],
    remove_prefixes: &[&str],
    pipes: Pipes,
) -> Result<(Child, Killer), AlefError> {
    let batch = is_batch_file(program);
    let (exe, mut line) = if batch {
        let (cmd_exe, line) = make_bat_command_line(program, args)?;
        (wide(cmd_exe.as_os_str())?, line)
    } else {
        let mut line = quote(program.as_os_str());
        let is_cmd = program
            .file_name()
            .is_some_and(|s| s.eq_ignore_ascii_case("cmd.exe"));
        for arg in args {
            line.push(' ');
            if is_cmd {
                line.push_str(arg);
            } else {
                line.push_str(&quote(OsStr::new(arg)));
            }
        }
        (wide(program.as_os_str())?, wide(OsStr::new(&line))?)
    };
    let cwd = wide(cwd.as_os_str())?;
    // A batch child is `cmd.exe`, which must not resolve other programs from the working folder.
    let extra: Vec<(String, String)> = if batch {
        vec![(
            "NoDefaultCurrentDirectoryInExePath".to_owned(),
            "1".to_owned(),
        )]
    } else {
        Vec::new()
    };
    let environment = environment_block(env, remove_prefixes, &extra)?;
    let (input, stdin) = pipe(true, pipes.stdin)?;
    let (output, stdout) = pipe(false, pipes.stdout)?;
    let (error, stderr) = pipe(false, pipes.stderr)?;
    let spawn_guard = SPAWN_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let inherit_guard = InheritGuard::new([
        input.as_raw_handle(),
        output.as_raw_handle(),
        error.as_raw_handle(),
    ])?;
    let handles = [
        input.as_raw_handle(),
        output.as_raw_handle(),
        error.as_raw_handle(),
    ];
    // SAFETY: `handles` outlives the attribute list and names three live inheritable handles.
    let mut attributes = unsafe {
        AttributeList::new(
            PROC_THREAD_ATTRIBUTE_HANDLE_LIST as usize,
            handles.as_ptr().cast(),
            std::mem::size_of_val(&handles),
        )
    }?;
    // SAFETY: zeroed startup/info are valid initial representations.
    let (mut extended, mut info): (STARTUPINFOEXW, PROCESS_INFORMATION) =
        unsafe { (std::mem::zeroed(), std::mem::zeroed()) };
    extended.lpAttributeList = attributes.ptr();
    let startup = &mut extended.StartupInfo;
    startup.cb = std::mem::size_of::<STARTUPINFOEXW>() as u32;
    startup.dwFlags = STARTF_USESTDHANDLES;
    startup.hStdInput = input.as_raw_handle();
    startup.hStdOutput = output.as_raw_handle();
    startup.hStdError = error.as_raw_handle();
    let has_console = !unsafe { GetConsoleWindow() }.is_null();
    // SAFETY: terminated buffers and live stdio handles; primary thread starts suspended.
    let created = unsafe {
        CreateProcessW(
            exe.as_ptr(),
            line.as_mut_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            1,
            process_creation_flags(has_console),
            environment.as_ptr().cast(),
            cwd.as_ptr(),
            startup,
            &mut info,
        )
    };
    drop(inherit_guard);
    drop(spawn_guard);
    if created == 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    // SAFETY: successful creation transfers two distinct handles.
    let (process, thread) = unsafe {
        (
            OwnedHandle::from_raw_handle(info.hProcess),
            OwnedHandle::from_raw_handle(info.hThread),
        )
    };
    let killer = match Killer::adopt_handle(process.as_raw_handle()) {
        Ok(k) => k,
        Err(e) => {
            // SAFETY: actual still-suspended owned process.
            unsafe {
                TerminateProcess(process.as_raw_handle(), 1);
            }
            return Err(e);
        }
    };
    let mut child = Child {
        process,
        pid: info.dwProcessId,
        stdin: None,
        stdout: None,
        stderr: None,
        killer: killer.clone(),
        status: None,
    };
    child.stdin = stdin
        .map(|h| tokio::process::ChildStdin::from_std(h.into()))
        .transpose()?;
    child.stdout = stdout
        .map(|h| tokio::process::ChildStdout::from_std(h.into()))
        .transpose()?;
    child.stderr = stderr
        .map(|h| tokio::process::ChildStderr::from_std(h.into()))
        .transpose()?;
    // SAFETY: exact primary thread from this CreateProcessW, job assignment completed.
    if unsafe { ResumeThread(thread.as_raw_handle()) } == u32::MAX {
        return Err(std::io::Error::last_os_error().into());
    }
    Ok((child, killer))
}

#[cfg(test)]
mod tests {
    use super::*;
    use alef_core::ErrorCode;
    use std::os::windows::ffi::OsStringExt;

    fn utf16(text: &str) -> Vec<u16> {
        text.encode_utf16().collect()
    }

    fn appended(arg: &str) -> Result<Vec<u16>, AlefError> {
        let mut cmd = Vec::new();
        append_bat_arg(&mut cmd, arg)?;
        Ok(cmd)
    }

    fn bat_line(script: &str, args: &[&str]) -> Result<(PathBuf, Vec<u16>), AlefError> {
        let args: Vec<String> = args.iter().map(|arg| (*arg).to_owned()).collect();
        make_bat_command_line(Path::new(script), &args)
    }

    /// Splits a terminated environment block into its NUL-separated entries.
    fn entries(block: &[u16]) -> Vec<Vec<u16>> {
        assert_eq!(block.last(), Some(&0), "terminated environment block");
        block[..block.len() - 1]
            .split(|&unit| unit == 0)
            .map(|entry| entry.to_vec())
            .collect()
    }

    #[test]
    fn batch_files_are_recognised_by_their_extension() {
        for path in ["run.cmd", "run.BAT", "run.Cmd", "C:\\tools\\x.Bat"] {
            assert!(is_batch_file(Path::new(path)), "{path}");
        }
        for path in [
            "run.exe",
            "run.com",
            "run",
            "C:\\tools\\run.ps1",
            "dir.cmd\\x",
        ] {
            assert!(!is_batch_file(Path::new(path)), "{path}");
        }
    }

    #[test]
    fn plain_batch_arguments_stay_unquoted() {
        let safe = "plain123-._/:?@\\#$*+";
        assert_eq!(appended(safe).unwrap(), utf16(safe));
    }

    #[test]
    fn batch_arguments_that_need_quotes_get_them() {
        assert_eq!(appended("hello world").unwrap(), utf16("\"hello world\""));
        assert_eq!(appended("").unwrap(), utf16("\"\""));
        assert_eq!(appended("back\\").unwrap(), utf16("\"back\\\\\""));
    }

    #[test]
    fn batch_arguments_escape_quotes_and_operators() {
        assert_eq!(appended("x\"&calc&").unwrap(), utf16("\"x\"\"&calc&\""));
    }

    #[test]
    fn batch_arguments_neutralise_percent_expansion() {
        assert_eq!(
            appended("%PATH%").unwrap(),
            utf16("\"%%cd:~,%PATH%%cd:~,%\"")
        );
    }

    #[test]
    fn batch_arguments_refuse_line_breaks_and_nuls() {
        for bad in ["a\rb", "a\nb", "a\0b"] {
            assert_eq!(
                appended(bad).unwrap_err().code,
                ErrorCode::InvalidArgument,
                "{bad:?}"
            );
        }
    }

    #[test]
    fn batch_script_paths_that_cannot_be_quoted_are_refused() {
        for bad in ["a\"b.cmd", "dir\\", "a\0b.cmd"] {
            assert_eq!(
                bat_line(bad, &[]).unwrap_err().code,
                ErrorCode::InvalidArgument,
                "{bad:?}"
            );
        }
    }

    #[test]
    fn a_batch_command_line_quotes_cmd_exe_the_script_and_its_arguments() {
        let (cmd_exe, line) =
            bat_line("C:\\tools\\build.cmd", &["plain", "two words", ""]).unwrap();
        assert!(cmd_exe.is_file(), "{}", cmd_exe.display());
        assert_eq!(line.last(), Some(&0));
        let text = String::from_utf16(&line[..line.len() - 1]).expect("utf-16 command line");
        let expected = format!(
            "{} /e:ON /v:OFF /d /s /c \"\"C:\\tools\\build.cmd\" plain \"two words\" \"\"\"",
            quote(cmd_exe.as_os_str())
        );
        assert_eq!(text, expected);
    }

    #[test]
    fn the_environment_block_preserves_unpaired_surrogates() {
        let key = "ALEF_TEST_UNPAIRED_SURROGATE";
        let value = OsString::from_wide(&[0x61, 0xD800, 0x62]);
        std::env::set_var(key, &value);
        let block = environment_block(&[], &[], &[]).expect("environment block");
        std::env::remove_var(key);
        let mut expected = utf16(key);
        expected.push(b'=' as u16);
        expected.extend_from_slice(&[0x61, 0xD800, 0x62]);
        assert!(
            entries(&block).contains(&expected),
            "the surrogate value survives the environment block"
        );
    }

    #[test]
    fn create_no_window_is_added_only_without_console() {
        let base = CREATE_SUSPENDED | CREATE_UNICODE_ENVIRONMENT | EXTENDED_STARTUPINFO_PRESENT;
        let with_console = process_creation_flags(true);
        assert_eq!(with_console, base);
        assert_eq!(with_console & CREATE_NO_WINDOW, 0);
        let without_console = process_creation_flags(false);
        assert_eq!(without_console, base | CREATE_NO_WINDOW);
        assert_ne!(without_console & CREATE_NO_WINDOW, 0);
    }

    #[test]
    fn poll_delay_backs_off_to_fifty_millis() {
        let mut delay = Duration::from_millis(5);
        for expected in [10, 20, 40, 50, 50] {
            delay = next_poll_delay(delay);
            assert_eq!(delay, Duration::from_millis(expected));
        }
    }

    #[test]
    fn created_pipe_handles_are_not_inheritable() {
        for (input, piped) in [(true, true), (false, true), (true, false), (false, false)] {
            let (child, parent) = pipe(input, piped).expect("pipe");
            let mut flags = 0;
            // SAFETY: live owned handle and valid output pointer.
            assert_ne!(
                unsafe { GetHandleInformation(child.as_raw_handle(), &mut flags) },
                0,
                "input={input} piped={piped}"
            );
            assert_eq!(
                flags & HANDLE_FLAG_INHERIT,
                0,
                "child input={input} piped={piped}"
            );
            if let Some(parent) = parent {
                let mut flags = 0;
                // SAFETY: live owned handle and valid output pointer.
                assert_ne!(
                    unsafe { GetHandleInformation(parent.as_raw_handle(), &mut flags) },
                    0,
                    "input={input} piped={piped}"
                );
                assert_eq!(
                    flags & HANDLE_FLAG_INHERIT,
                    0,
                    "parent input={input} piped={piped}"
                );
            }
        }
    }

    #[test]
    fn extra_environment_entries_override_env() {
        let name = "NoDefaultCurrentDirectoryInExePath";
        let env = vec![(name.to_owned(), "0".to_owned())];
        let extra = vec![(name.to_owned(), "1".to_owned())];
        let block = environment_block(&env, &[], &extra).expect("environment block");
        let all = entries(&block);
        assert!(all.contains(&utf16(&format!("{name}=1"))));
        assert!(!all.contains(&utf16(&format!("{name}=0"))));
    }
}
