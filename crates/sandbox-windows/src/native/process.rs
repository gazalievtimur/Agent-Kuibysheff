//! Suspended AppContainer process launch, token checks, wait, and output capture.

use std::mem;
use std::path::{Path, PathBuf};
use std::ptr;
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

use windows_sys::Win32::Foundation::{
    CloseHandle, LocalFree, FALSE, GENERIC_READ, HANDLE, INVALID_HANDLE_VALUE, TRUE, WAIT_OBJECT_0,
    WAIT_TIMEOUT,
};
use windows_sys::Win32::NetworkManagement::WindowsFirewall::NetworkIsolationGetAppContainerConfig;
use windows_sys::Win32::Security::Authorization::ConvertStringSidToSidW;
use windows_sys::Win32::Security::{
    EqualSid, GetTokenInformation, TokenAppContainerSid, TokenCapabilities, TokenIsAppContainer,
    PSID, SECURITY_ATTRIBUTES, SECURITY_CAPABILITIES, SID_AND_ATTRIBUTES,
    TOKEN_APPCONTAINER_INFORMATION, TOKEN_GROUPS, TOKEN_QUERY,
};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, ReadFile, FILE_ATTRIBUTE_NORMAL, FILE_SHARE_READ, OPEN_EXISTING,
};
use windows_sys::Win32::System::JobObjects::IsProcessInJob;
use windows_sys::Win32::System::Memory::{GetProcessHeap, HeapFree};
use windows_sys::Win32::System::Threading::{
    CreateProcessW, DeleteProcThreadAttributeList, GetExitCodeProcess,
    InitializeProcThreadAttributeList, OpenProcessToken, ResumeThread, TerminateProcess,
    UpdateProcThreadAttribute, WaitForSingleObject, CREATE_SUSPENDED, CREATE_UNICODE_ENVIRONMENT,
    EXTENDED_STARTUPINFO_PRESENT, PROCESS_INFORMATION, PROC_THREAD_ATTRIBUTE_SECURITY_CAPABILITIES,
    STARTF_USESTDHANDLES, STARTUPINFOEXW,
};

use crate::error::{SandboxStage, SandboxWindowsError};
use crate::native::acl::{AclJournal, ACCESS_EXECUTE, ACCESS_READ, ACCESS_WRITE};
use crate::native::cwd_link::CwdJunction;
use crate::native::folder::appcontainer_folder;
use crate::native::job::JobObject;
use crate::native::pipes::PipePair;
use crate::native::profile::AppContainerProfile;
use crate::native::util::{
    build_command_line, build_environment_block, path_to_wide_null, setup_last, to_wide_null,
};
use crate::request::{SandboxLaunchRequest, SandboxLaunchResult};
use crate::OwnedHandle;

struct AttrList {
    buffer: Vec<u8>,
}

impl AttrList {
    fn new(attribute_count: u32) -> Result<Self, SandboxWindowsError> {
        let mut size = 0usize;
        // SAFETY: size-query call with a null list pointer is required by the API.
        let _ = unsafe {
            InitializeProcThreadAttributeList(ptr::null_mut(), attribute_count, 0, &mut size)
        };
        if size == 0 {
            return Err(setup_last(
                SandboxStage::CreateProcess,
                "InitializeProcThreadAttributeList size query",
            ));
        }
        let mut buffer = vec![0u8; size];
        // SAFETY: buffer is large enough for `attribute_count` attributes.
        let ok = unsafe {
            InitializeProcThreadAttributeList(
                buffer.as_mut_ptr().cast(),
                attribute_count,
                0,
                &mut size,
            )
        };
        if ok == 0 {
            return Err(setup_last(
                SandboxStage::CreateProcess,
                "InitializeProcThreadAttributeList",
            ));
        }
        Ok(Self { buffer })
    }

    fn as_mut_ptr(
        &mut self,
    ) -> windows_sys::Win32::System::Threading::LPPROC_THREAD_ATTRIBUTE_LIST {
        self.buffer.as_mut_ptr().cast()
    }
}

impl Drop for AttrList {
    fn drop(&mut self) {
        // SAFETY: list was initialized by InitializeProcThreadAttributeList.
        unsafe {
            DeleteProcThreadAttributeList(self.buffer.as_mut_ptr().cast());
        }
    }
}

/// Applies filesystem ACL grants required by `request`.
pub fn apply_access_grants(
    journal: &mut AclJournal,
    package_sid: PSID,
    request: &SandboxLaunchRequest,
) -> Result<(), SandboxWindowsError> {
    for path in &request.home_write {
        journal.grant_tree(path, package_sid, ACCESS_WRITE)?;
    }
    for path in &request.home_read {
        journal.grant_tree(path, package_sid, ACCESS_READ)?;
    }
    for path in &request.runtime_read_roots {
        journal.grant_runtime_root(path, package_sid)?;
    }
    journal.grant_path(&request.executable, package_sid, ACCESS_EXECUTE, true)?;
    if let Some(parent) = request.executable.parent() {
        if parent.exists() {
            journal.grant_path(parent, package_sid, ACCESS_EXECUTE, true)?;
        }
    }
    // Traverse the cwd node only. Tree-wide execute here would expose siblings
    // of a strict grant such as `out/`.
    journal.grant_path(&request.cwd, package_sid, ACCESS_EXECUTE, false)?;
    journal.grant_ancestor_traverse(&request.cwd, package_sid);
    for path in request
        .home_read
        .iter()
        .chain(&request.home_write)
        .chain(&request.runtime_read_roots)
    {
        journal.grant_ancestor_traverse(path, package_sid);
    }
    journal.grant_ancestor_traverse(&request.executable, package_sid);
    journal.grant_nul_device(package_sid);
    Ok(())
}

/// Ensures the package SID is not present in the global loopback exemption list.
pub fn assert_no_loopback_exemption(package_sid: PSID) -> Result<(), SandboxWindowsError> {
    let mut count = 0u32;
    let mut list: *mut SID_AND_ATTRIBUTES = ptr::null_mut();
    // SAFETY: NetworkIsolationGetAppContainerConfig allocates `list` on success.
    let status = unsafe { NetworkIsolationGetAppContainerConfig(&mut count, &mut list) };
    if status != 0 {
        return Err(SandboxWindowsError::unavailable(format!(
            "NetworkIsolationGetAppContainerConfig failed status={status}"
        )));
    }
    let result = (|| {
        if list.is_null() || count == 0 {
            return Ok(());
        }
        for i in 0..count as usize {
            // SAFETY: `list` has `count` SID_AND_ATTRIBUTES entries.
            let entry = unsafe { &*list.add(i) };
            // SAFETY: EqualSid compares two valid SIDs.
            let same = unsafe { EqualSid(package_sid, entry.Sid) };
            if same != FALSE {
                return Err(SandboxWindowsError::setup(
                    SandboxStage::TokenCheck,
                    "AppContainer SID is loopback-exempt",
                ));
            }
        }
        Ok(())
    })();
    if !list.is_null() {
        // SAFETY: list was allocated for NetworkIsolationGetAppContainerConfig.
        unsafe {
            HeapFree(GetProcessHeap(), 0, list.cast());
        }
    }
    result
}

fn open_nul_inheritable() -> Result<OwnedHandle, SandboxWindowsError> {
    let nul = to_wide_null(r"\\.\NUL");
    let mut sa = SECURITY_ATTRIBUTES {
        nLength: mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: ptr::null_mut(),
        bInheritHandle: TRUE,
    };
    // SAFETY: open NUL as a readable, inheritable stdin for the child.
    let raw = unsafe {
        CreateFileW(
            nul.as_ptr(),
            GENERIC_READ,
            FILE_SHARE_READ,
            &mut sa,
            OPEN_EXISTING,
            FILE_ATTRIBUTE_NORMAL,
            ptr::null_mut(),
        )
    };
    if raw.is_null() || raw == INVALID_HANDLE_VALUE {
        return Err(setup_last(SandboxStage::Pipes, "CreateFileW(NUL)"));
    }
    // SAFETY: uniquely owned NUL handle.
    Ok(unsafe { OwnedHandle::from_raw(raw) })
}

fn read_pipe_bounded(handle: OwnedHandle, max_chars: usize) -> (String, bool) {
    let mut bytes = Vec::new();
    let mut buf = [0u8; 4096];
    let max_bytes = max_chars.saturating_mul(4).saturating_add(64);
    let mut truncated = false;
    loop {
        let mut read = 0u32;
        // SAFETY: ReadFile on an owned pipe read end.
        let ok = unsafe {
            ReadFile(
                handle.as_raw(),
                buf.as_mut_ptr(),
                buf.len() as u32,
                &mut read,
                ptr::null_mut(),
            )
        };
        if ok == 0 || read == 0 {
            break;
        }
        let chunk = &buf[..read as usize];
        if !truncated {
            let remaining = max_bytes.saturating_sub(bytes.len());
            if remaining > 0 {
                let keep = remaining.min(chunk.len());
                bytes.extend_from_slice(&chunk[..keep]);
                if keep < chunk.len() {
                    truncated = true;
                }
            } else {
                truncated = true;
            }
        }
    }
    let lossy = String::from_utf8_lossy(&bytes);
    if truncated || lossy.chars().count() > max_chars {
        let truncated: String = lossy.chars().take(max_chars).collect();
        (truncated, true)
    } else {
        (lossy.into_owned(), false)
    }
}

struct LaunchedProcess {
    process: OwnedHandle,
    thread: OwnedHandle,
}

/// Terminates a newly created process if launch setup fails before the caller
/// takes ownership. Closing the process handle does not kill a suspended
/// AppContainer that was never assigned to a job.
struct KillOnDrop {
    process: HANDLE,
    armed: bool,
}

impl KillOnDrop {
    fn arm(process: HANDLE) -> Self {
        Self {
            process,
            armed: true,
        }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for KillOnDrop {
    fn drop(&mut self) {
        if !self.armed || self.process.is_null() || self.process == INVALID_HANDLE_VALUE {
            return;
        }
        // SAFETY: `process` is still a valid handle owned by `LaunchedProcess`'s
        // `OwnedHandle`; TerminateProcess is best-effort before that handle closes.
        let _ = unsafe { TerminateProcess(self.process, 1) };
        let _ = unsafe { WaitForSingleObject(self.process, 2_000) };
    }
}

/// Win32 GetExitCodeProcess value meaning the process has not exited.
const STILL_ACTIVE: u32 = 259;

/// `internetClient` and `privateNetworkClientServer`. Loopback stays closed.
const NETWORK_CAPABILITY_SDDLS: [&str; 2] = ["S-1-15-3-1", "S-1-15-3-3"];
/// `SE_GROUP_ENABLED` — required on AppContainer capability SIDs.
const SE_GROUP_ENABLED: u32 = 0x0000_0004;

struct NetworkCapabilities {
    sids: Vec<PSID>,
    attrs: Vec<SID_AND_ATTRIBUTES>,
}

impl NetworkCapabilities {
    fn create() -> Result<Self, SandboxWindowsError> {
        let mut sids = Vec::with_capacity(NETWORK_CAPABILITY_SDDLS.len());
        for sddl in NETWORK_CAPABILITY_SDDLS {
            sids.push(alloc_sid(sddl)?);
        }
        let attrs = sids
            .iter()
            .map(|sid| SID_AND_ATTRIBUTES {
                Sid: *sid,
                Attributes: SE_GROUP_ENABLED,
            })
            .collect();
        Ok(Self { sids, attrs })
    }

    fn as_mut_ptr(&mut self) -> *mut SID_AND_ATTRIBUTES {
        self.attrs.as_mut_ptr()
    }

    fn len(&self) -> u32 {
        u32::try_from(self.attrs.len()).unwrap_or(u32::MAX)
    }

    fn sids(&self) -> &[PSID] {
        &self.sids
    }
}

impl Drop for NetworkCapabilities {
    fn drop(&mut self) {
        for sid in &self.sids {
            if !sid.is_null() {
                // SAFETY: ConvertStringSidToSidW allocated this SID with LocalAlloc.
                unsafe {
                    LocalFree(sid.cast());
                }
            }
        }
    }
}

fn alloc_sid(sddl: &str) -> Result<PSID, SandboxWindowsError> {
    let wide = to_wide_null(sddl);
    let mut sid: PSID = ptr::null_mut();
    // SAFETY: ConvertStringSidToSidW writes an allocated SID on success.
    let ok = unsafe { ConvertStringSidToSidW(wide.as_ptr(), &mut sid) };
    if ok == 0 || sid.is_null() {
        return Err(setup_last(
            SandboxStage::TokenCheck,
            &format!("ConvertStringSidToSidW({sddl})"),
        ));
    }
    Ok(sid)
}

fn capability_set_matches(groups: &TOKEN_GROUPS, expected: &[PSID]) -> bool {
    if groups.GroupCount as usize != expected.len() {
        return false;
    }
    let base = std::ptr::addr_of!(groups.Groups).cast::<SID_AND_ATTRIBUTES>();
    let mut matched = vec![false; expected.len()];
    for index in 0..expected.len() {
        // SAFETY: GetTokenInformation wrote `GroupCount` SID_AND_ATTRIBUTES entries.
        let entry = unsafe { &*base.add(index) };
        for (expected_index, expected_sid) in expected.iter().enumerate() {
            // SAFETY: both SIDs are allocated and non-null for this check.
            let same = unsafe { EqualSid(entry.Sid, *expected_sid) };
            if same != FALSE {
                matched[expected_index] = true;
            }
        }
    }
    matched.iter().all(|ok| *ok)
}

fn create_suspended_appcontainer(
    request: &SandboxLaunchRequest,
    profile: &AppContainerProfile,
    job: &JobObject,
    stdin: &OwnedHandle,
    stdout_writer: HANDLE,
    stderr_writer: HANDLE,
) -> Result<LaunchedProcess, SandboxWindowsError> {
    let mut attr = AttrList::new(2)?;
    let mut network = NetworkCapabilities::create()?;
    let mut caps = SECURITY_CAPABILITIES {
        AppContainerSid: profile.sid(),
        Capabilities: network.as_mut_ptr(),
        CapabilityCount: network.len(),
        Reserved: 0,
    };
    // SAFETY: attribute list owns the SECURITY_CAPABILITIES pointer for CreateProcess lifetime.
    let ok = unsafe {
        UpdateProcThreadAttribute(
            attr.as_mut_ptr(),
            0,
            PROC_THREAD_ATTRIBUTE_SECURITY_CAPABILITIES as usize,
            ptr::from_mut(&mut caps).cast(),
            mem::size_of::<SECURITY_CAPABILITIES>(),
            ptr::null_mut(),
            ptr::null(),
        )
    };
    if ok == 0 {
        return Err(setup_last(
            SandboxStage::CreateProcess,
            "UpdateProcThreadAttribute(SECURITY_CAPABILITIES)",
        ));
    }

    let mut handles = [stdin.as_raw(), stdout_writer, stderr_writer];
    // SAFETY: HANDLE_LIST references inheritable handles valid through CreateProcessW.
    let ok = unsafe {
        UpdateProcThreadAttribute(
            attr.as_mut_ptr(),
            0,
            windows_sys::Win32::System::Threading::PROC_THREAD_ATTRIBUTE_HANDLE_LIST as usize,
            handles.as_mut_ptr().cast(),
            mem::size_of_val(&handles),
            ptr::null_mut(),
            ptr::null(),
        )
    };
    if ok == 0 {
        return Err(setup_last(
            SandboxStage::CreateProcess,
            "UpdateProcThreadAttribute(HANDLE_LIST)",
        ));
    }

    // SAFETY: STARTUPINFOEXW is a Win32 POD struct; all-bits-zero is a valid representation
    // before we set `cb`, std handles, and the attribute list pointer.
    let mut siex: STARTUPINFOEXW = unsafe { mem::zeroed() };
    siex.StartupInfo.cb = mem::size_of::<STARTUPINFOEXW>() as u32;
    siex.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
    siex.StartupInfo.hStdInput = stdin.as_raw();
    siex.StartupInfo.hStdOutput = stdout_writer;
    siex.StartupInfo.hStdError = stderr_writer;
    siex.lpAttributeList = attr.as_mut_ptr();

    let app_name = path_to_wide_null(&request.executable);
    let mut cmd_line = build_command_line(&request.executable, &request.argv)?;
    let runtime_env = minimal_runtime_env(request, &request.cwd)?;
    let env = build_environment_block(&runtime_env)?;
    let cwd = path_to_wide_null(&request.cwd);

    // SAFETY: PROCESS_INFORMATION is a Win32 POD struct; all-bits-zero is valid until
    // CreateProcessW overwrites the process and thread handles on success.
    let mut pi: PROCESS_INFORMATION = unsafe { mem::zeroed() };
    let flags = CREATE_SUSPENDED | EXTENDED_STARTUPINFO_PRESENT | CREATE_UNICODE_ENVIRONMENT;
    // SAFETY: all buffers are NUL-terminated; siex attribute list is initialized.
    let ok = unsafe {
        CreateProcessW(
            app_name.as_ptr(),
            cmd_line.as_mut_ptr(),
            ptr::null(),
            ptr::null(),
            TRUE,
            flags,
            env.as_ptr().cast(),
            cwd.as_ptr(),
            ptr::from_ref(&siex.StartupInfo),
            &mut pi,
        )
    };
    if ok == 0 {
        return Err(setup_last(SandboxStage::CreateProcess, "CreateProcessW"));
    }

    // SAFETY: CreateProcessW returned unique process/thread handles.
    let process = unsafe { OwnedHandle::from_raw(pi.hProcess) };
    let thread = unsafe { OwnedHandle::from_raw(pi.hThread) };
    let mut kill_on_drop = KillOnDrop::arm(process.as_raw());

    job.assign(process.as_raw())?;
    verify_suspended_token(process.as_raw(), profile.sid(), job, network.sids())?;
    kill_on_drop.disarm();
    Ok(LaunchedProcess { process, thread })
}

fn verify_suspended_token(
    process: HANDLE,
    expected_sid: PSID,
    job: &JobObject,
    expected_capabilities: &[PSID],
) -> Result<(), SandboxWindowsError> {
    let mut token_raw: HANDLE = ptr::null_mut();
    // SAFETY: OpenProcessToken on a valid suspended process.
    let ok = unsafe { OpenProcessToken(process, TOKEN_QUERY, &mut token_raw) };
    if ok == 0 {
        return Err(setup_last(SandboxStage::TokenCheck, "OpenProcessToken"));
    }
    // SAFETY: token handle uniquely owned.
    let token = unsafe { OwnedHandle::from_raw(token_raw) };

    let mut is_ac: u32 = 0;
    let mut ret_len = 0u32;
    // SAFETY: TokenIsAppContainer writes a DWORD into is_ac.
    let ok = unsafe {
        GetTokenInformation(
            token.as_raw(),
            TokenIsAppContainer,
            ptr::from_mut(&mut is_ac).cast(),
            mem::size_of::<u32>() as u32,
            &mut ret_len,
        )
    };
    if ok == 0 || is_ac == 0 {
        return Err(SandboxWindowsError::setup(
            SandboxStage::TokenCheck,
            "process token is not an AppContainer",
        ));
    }

    let mut sid_buf = vec![0u8; 256];
    ret_len = 0;
    // SAFETY: TokenAppContainerSid fills TOKEN_APPCONTAINER_INFORMATION into sid_buf.
    let ok = unsafe {
        GetTokenInformation(
            token.as_raw(),
            TokenAppContainerSid,
            sid_buf.as_mut_ptr().cast(),
            sid_buf.len() as u32,
            &mut ret_len,
        )
    };
    if ok == 0 {
        return Err(setup_last(
            SandboxStage::TokenCheck,
            "GetTokenInformation(TokenAppContainerSid)",
        ));
    }
    // SAFETY: buffer holds TOKEN_APPCONTAINER_INFORMATION on success.
    let info = unsafe { &*sid_buf.as_ptr().cast::<TOKEN_APPCONTAINER_INFORMATION>() };
    // SAFETY: compare expected package SID with token AppContainer SID.
    let same = unsafe { EqualSid(expected_sid, info.TokenAppContainer) };
    if same == FALSE {
        return Err(SandboxWindowsError::setup(
            SandboxStage::TokenCheck,
            "AppContainer SID mismatch",
        ));
    }

    let mut cap_len = 0u32;
    // SAFETY: size probe for TokenCapabilities.
    let _ = unsafe {
        GetTokenInformation(
            token.as_raw(),
            TokenCapabilities,
            ptr::null_mut(),
            0,
            &mut cap_len,
        )
    };
    if cap_len > 0 {
        let mut cap_buf = vec![0u8; cap_len as usize];
        // SAFETY: retrieve capability groups.
        let ok = unsafe {
            GetTokenInformation(
                token.as_raw(),
                TokenCapabilities,
                cap_buf.as_mut_ptr().cast(),
                cap_len,
                &mut cap_len,
            )
        };
        if ok == 0 {
            return Err(setup_last(
                SandboxStage::TokenCheck,
                "GetTokenInformation(TokenCapabilities)",
            ));
        }
        // SAFETY: buffer starts with TOKEN_GROUPS.
        let groups = unsafe { &*cap_buf.as_ptr().cast::<TOKEN_GROUPS>() };
        if !capability_set_matches(groups, expected_capabilities) {
            return Err(SandboxWindowsError::setup(
                SandboxStage::TokenCheck,
                format!(
                    "AppContainer capabilities mismatch: count {}",
                    groups.GroupCount
                ),
            ));
        }
    }

    assert_no_loopback_exemption(expected_sid)?;

    let mut in_job = FALSE;
    // SAFETY: IsProcessInJob checks membership in our job object.
    let ok = unsafe { IsProcessInJob(process, job.as_raw(), &mut in_job) };
    if ok == 0 || in_job == FALSE {
        return Err(SandboxWindowsError::setup(
            SandboxStage::TokenCheck,
            "process is not in the sandbox job",
        ));
    }
    Ok(())
}

/// Full AppContainer launch: grants → optionally stage under profile folder → create → wait.
pub fn run_sandboxed(
    request: &SandboxLaunchRequest,
    profile: &AppContainerProfile,
    journal: &mut AclJournal,
) -> Result<SandboxLaunchResult, SandboxWindowsError> {
    apply_access_grants(journal, profile.sid(), request)?;
    assert_no_loopback_exemption(profile.sid())?;

    let staged = stage_launch(request, profile.sid())?;
    let mut staged_request = SandboxLaunchRequest {
        executable: staged.executable,
        argv: request.argv.clone(),
        cwd: staged.cwd,
        env: request.env.clone(),
        home_read: request.home_read.clone(),
        home_write: request.home_write.clone(),
        runtime_read_roots: request.runtime_read_roots.clone(),
        deadline: request.deadline,
        max_output_chars: request.max_output_chars,
        allow_children: request.allow_children,
        max_processes: request.max_processes,
    };
    // Held until this function returns, which is after git has exited.
    let _git_cwd = git_cwd_junction(journal, profile.sid(), &mut staged_request)?;

    let process_limit = if request.allow_children {
        request.max_processes
    } else {
        1
    };
    let job = JobObject::create(Some(process_limit), None)?;
    let stdout = PipePair::create_inheritable()?;
    let stderr = PipePair::create_inheritable()?;
    let stdin = open_nul_inheritable()?;

    let launched = create_suspended_appcontainer(
        &staged_request,
        profile,
        &job,
        &stdin,
        stdout.writer.as_raw(),
        stderr.writer.as_raw(),
    )?;

    // Close write ends in the parent before resume so a quick child exit yields EOF.
    drop(stdout.writer);
    drop(stderr.writer);
    drop(stdin);

    // HANDLEs are opaque kernel refs; transfer ownership across threads via usize.
    let stdout_bits = stdout.reader.into_raw() as usize;
    let stderr_bits = stderr.reader.into_raw() as usize;
    let max_chars = request.max_output_chars;
    let (stdout_tx, stdout_rx) = mpsc::channel();
    let (stderr_tx, stderr_rx) = mpsc::channel();
    thread::spawn(move || {
        // SAFETY: bits uniquely own the pipe read handle from into_raw.
        let handle = unsafe { OwnedHandle::from_raw(stdout_bits as HANDLE) };
        let _ = stdout_tx.send(read_pipe_bounded(handle, max_chars));
    });
    thread::spawn(move || {
        // SAFETY: bits uniquely own the pipe read handle from into_raw.
        let handle = unsafe { OwnedHandle::from_raw(stderr_bits as HANDLE) };
        let _ = stderr_tx.send(read_pipe_bounded(handle, max_chars));
    });

    // SAFETY: ResumeThread on the primary suspended thread.
    let resumed = unsafe { ResumeThread(launched.thread.as_raw()) };
    if resumed == u32::MAX {
        job.terminate(1);
        return Err(setup_last(SandboxStage::Resume, "ResumeThread"));
    }

    let timeout_ms = duration_to_millis(request.deadline);
    // SAFETY: wait on the process handle.
    let wait = unsafe { WaitForSingleObject(launched.process.as_raw(), timeout_ms) };
    let mut timed_out = false;
    if wait == WAIT_TIMEOUT {
        timed_out = true;
        // SAFETY: force-kill the primary process then the whole job tree.
        let _ = unsafe { TerminateProcess(launched.process.as_raw(), 1) };
        job.terminate(1);
        // SAFETY: wait for termination after kill; do not report success if still alive.
        let waited = unsafe { WaitForSingleObject(launched.process.as_raw(), 5_000) };
        if waited != WAIT_OBJECT_0 {
            return Err(SandboxWindowsError::TimeoutCleanup {
                reason: "process still alive after TerminateProcess".to_string(),
            });
        }
    } else if wait != WAIT_OBJECT_0 {
        // SAFETY: WaitForSingleObject failed; force-kill the primary process then the job tree.
        let _ = unsafe { TerminateProcess(launched.process.as_raw(), 1) };
        job.terminate(1);
        return Err(setup_last(SandboxStage::Resume, "WaitForSingleObject"));
    }

    let mut exit_code = 1u32;
    // SAFETY: process has exited or been terminated.
    let _ = unsafe { GetExitCodeProcess(launched.process.as_raw(), &mut exit_code) };
    if exit_code == STILL_ACTIVE {
        return Err(SandboxWindowsError::TimeoutCleanup {
            reason: "GetExitCodeProcess still reports STILL_ACTIVE after wait".to_string(),
        });
    }

    // Drop process handles before joining readers so pipe write ends can close.
    drop(launched);

    let stdout_text = recv_output(stdout_rx, Duration::from_secs(3))?;
    let stderr_text = recv_output(stderr_rx, Duration::from_secs(3))?;

    Ok(SandboxLaunchResult {
        stdout: stdout_text.0,
        stderr: stderr_text.0,
        stdout_truncated: stdout_text.1,
        stderr_truncated: stderr_text.1,
        exit_code: Some(exit_code as i32),
        timed_out,
    })
}

fn recv_output(
    rx: mpsc::Receiver<(String, bool)>,
    timeout: Duration,
) -> Result<(String, bool), SandboxWindowsError> {
    rx.recv_timeout(timeout)
        .map_err(|_| SandboxWindowsError::TimeoutCleanup {
            reason: "pipe reader still blocked after process wait".to_string(),
        })
}

fn duration_to_millis(deadline: Duration) -> u32 {
    u32::try_from(deadline.as_millis()).unwrap_or(u32::MAX)
}

fn minimal_runtime_env(
    request: &SandboxLaunchRequest,
    profile_cwd: &Path,
) -> Result<std::collections::BTreeMap<String, String>, SandboxWindowsError> {
    let mut env = request.env.clone();
    let system_root = std::env::var_os("SystemRoot")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(r"C:\Windows"));
    let system_root_s = system_root.to_string_lossy().into_owned();
    let profile_s = profile_cwd.to_string_lossy().into_owned();
    let drive = if system_root_s.len() >= 2 {
        system_root_s[..2].to_string()
    } else {
        "C:".to_string()
    };

    env.entry("SystemRoot".to_string())
        .or_insert_with(|| system_root_s.clone());
    env.entry("windir".to_string())
        .or_insert_with(|| system_root_s.clone());
    env.entry("SystemDrive".to_string()).or_insert(drive);
    env.insert("PATH".to_string(), sandbox_path(&request.executable));
    apply_git_env(&mut env, &request.executable);
    // AppContainer process init expects these; point them at the package profile folder.
    env.entry("USERPROFILE".to_string())
        .or_insert_with(|| profile_s.clone());
    env.entry("HOMEPATH".to_string())
        .or_insert_with(|| profile_s.clone());
    env.entry("LOCALAPPDATA".to_string())
        .or_insert_with(|| profile_s.clone());
    env.entry("APPDATA".to_string())
        .or_insert_with(|| profile_s.clone());
    env.entry("TEMP".to_string())
        .or_insert_with(|| profile_s.clone());
    env.entry("TMP".to_string())
        .or_insert_with(|| profile_s.clone());
    Ok(env)
}

struct StagedLaunch {
    executable: PathBuf,
    cwd: PathBuf,
}

fn path_is_under(root: &Path, candidate: &Path) -> bool {
    let Ok(root) = std::fs::canonicalize(root) else {
        return false;
    };
    let Ok(candidate) = std::fs::canonicalize(candidate) else {
        return false;
    };
    candidate.starts_with(&root)
}

/// Chooses how to present the payload executable to `CreateProcessW`.
///
/// Interpreters that already live under an ACL-granted `runtime_read_roots` entry
/// (for example a staged Python tree) are launched in place so sibling DLLs and
/// `Lib/` stay resolvable and `cwd` remains the policy home.
///
/// Bare fixtures with no runtime roots are still copied into the AppContainer
/// profile folder (self-contained test binaries).
fn stage_launch(
    request: &SandboxLaunchRequest,
    package_sid: PSID,
) -> Result<StagedLaunch, SandboxWindowsError> {
    if should_launch_in_place(request) {
        return Ok(StagedLaunch {
            executable: request.executable.clone(),
            cwd: request.cwd.clone(),
        });
    }

    stage_in_profile_folder(request, package_sid)
}

/// Installed tools keep their real path so relative helpers (`git`, Python `Lib/`) resolve.
fn should_launch_in_place(request: &SandboxLaunchRequest) -> bool {
    crate::native::acl::is_os_code_plane(&request.executable)
        || request
            .runtime_read_roots
            .iter()
            .any(|root| path_is_under(root, &request.executable))
}

fn sandbox_path(executable: &Path) -> String {
    let mut dirs = Vec::new();
    if let Some(product) = crate::native::acl::program_files_product_root(executable) {
        dirs.extend(toolchain_bin_dirs(&product));
    }
    let system_root = std::env::var_os("SystemRoot")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(r"C:\Windows"));
    dirs.push(system_root.join("System32"));
    join_path_env(&dirs)
}

pub(crate) fn toolchain_bin_dirs(product: &Path) -> Vec<PathBuf> {
    const RELS: &[&str] = &[
        "cmd",
        "bin",
        "usr/bin",
        "mingw64/bin",
        "mingw64/libexec/git-core",
    ];
    RELS.iter()
        .map(|rel| product.join(rel))
        .filter(|path| path.is_dir())
        .collect()
}

pub(crate) fn join_path_env(dirs: &[PathBuf]) -> String {
    dirs.iter()
        .map(|dir| dir.display().to_string())
        .collect::<Vec<_>>()
        .join(";")
}

fn is_git_executable(executable: &Path) -> bool {
    executable
        .file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| {
            name.eq_ignore_ascii_case("git") || name.eq_ignore_ascii_case("git.exe")
        })
}

/// Points git at a junction under `ProgramData` when that link can be created.
///
/// The real working tree stays the junction target. Listing `C:\Users` is not
/// required to resolve the link path. Setup failures fail the launch instead of
/// falling back to a cwd that AppContainer often cannot list.
fn git_cwd_junction(
    journal: &mut AclJournal,
    package_sid: PSID,
    request: &mut SandboxLaunchRequest,
) -> Result<Option<CwdJunction>, SandboxWindowsError> {
    if !is_git_executable(&request.executable) {
        return Ok(None);
    }
    let link = CwdJunction::mount(&request.cwd)?;
    journal.grant_reparse_point(link.path(), package_sid, ACCESS_EXECUTE)?;
    if let Some(parent) = link.path().parent() {
        journal.grant_ancestor_traverse(parent, package_sid);
        journal.grant_path(parent, package_sid, ACCESS_EXECUTE, false)?;
    }
    request.cwd = link.path().to_path_buf();
    Ok(Some(link))
}

fn apply_git_env(env: &mut std::collections::BTreeMap<String, String>, executable: &Path) {
    if !is_git_executable(executable) {
        return;
    }
    env.entry("GIT_TERMINAL_PROMPT".to_string())
        .or_insert_with(|| "0".to_string());
    env.entry("GIT_CONFIG_COUNT".to_string())
        .or_insert_with(|| "1".to_string());
    env.entry("GIT_CONFIG_KEY_0".to_string())
        .or_insert_with(|| "safe.directory".to_string());
    env.entry("GIT_CONFIG_VALUE_0".to_string())
        .or_insert_with(|| "*".to_string());
}

/// Copies the executable (and sibling DLLs) into the AppContainer profile folder.
fn stage_in_profile_folder(
    request: &SandboxLaunchRequest,
    package_sid: PSID,
) -> Result<StagedLaunch, SandboxWindowsError> {
    let folder = appcontainer_folder(package_sid)?;
    std::fs::create_dir_all(&folder).map_err(|err| {
        SandboxWindowsError::setup(
            SandboxStage::Profile,
            format!("create profile folder {}: {err}", folder.display()),
        )
    })?;

    let file_name =
        request
            .executable
            .file_name()
            .ok_or_else(|| SandboxWindowsError::PolicyDenied {
                reason: "executable has no file name".to_string(),
            })?;
    let staged_exe = folder.join(file_name);
    std::fs::copy(&request.executable, &staged_exe).map_err(|err| {
        SandboxWindowsError::setup(
            SandboxStage::AclGrant,
            format!(
                "stage executable {} -> {}: {err}",
                request.executable.display(),
                staged_exe.display()
            ),
        )
    })?;

    // Interpreters often need adjacent DLLs (e.g. python312.dll next to python.exe).
    if let Some(parent) = request.executable.parent() {
        let entries = std::fs::read_dir(parent).map_err(|err| {
            SandboxWindowsError::setup(
                SandboxStage::AclGrant,
                format!("read executable directory {}: {err}", parent.display()),
            )
        })?;
        for entry in entries {
            let entry = entry.map_err(|err| {
                SandboxWindowsError::setup(
                    SandboxStage::AclGrant,
                    format!(
                        "read executable directory entry {}: {err}",
                        parent.display()
                    ),
                )
            })?;
            let path = entry.path();
            let Some(name) = path.file_name() else {
                continue;
            };
            let is_dll = path
                .extension()
                .and_then(|ext| ext.to_str())
                .is_some_and(|ext| ext.eq_ignore_ascii_case("dll"));
            if !is_dll {
                continue;
            }
            let dest = folder.join(name);
            std::fs::copy(&path, &dest).map_err(|err| {
                SandboxWindowsError::setup(
                    SandboxStage::AclGrant,
                    format!(
                        "stage sibling DLL {} -> {}: {err}",
                        path.display(),
                        dest.display()
                    ),
                )
            })?;
        }
    }

    Ok(StagedLaunch {
        executable: staged_exe,
        // Keep policy cwd (home); profile folder is only for the staged image.
        cwd: request.cwd.clone(),
    })
}

#[allow(dead_code)]
fn _keep_close_handle_import() {
    let _ = (CloseHandle, Path::new("."));
}

#[cfg(test)]
mod tests {
    use super::{join_path_env, toolchain_bin_dirs};
    use std::path::PathBuf;

    #[test]
    fn toolchain_path_includes_existing_git_bins_and_not_the_host_path() {
        let product = tempfile::tempdir().expect("product");
        let mingw = product.path().join("mingw64").join("bin");
        std::fs::create_dir_all(&mingw).expect("mingw");
        std::fs::create_dir_all(product.path().join("cmd")).expect("cmd");
        let dirs = toolchain_bin_dirs(product.path());
        let joined = join_path_env(&dirs);
        let parts: Vec<&str> = joined.split(';').collect();
        assert_eq!(
            parts.len(),
            dirs.len(),
            "joined PATH parts: {parts:?} dirs: {dirs:?}"
        );
        for (part, dir) in parts.iter().zip(dirs.iter()) {
            assert_eq!(PathBuf::from(*part), *dir);
        }
        assert_eq!(dirs.len(), 2, "expected cmd and mingw64/bin only: {dirs:?}");
        for dir in &dirs {
            assert!(dir.starts_with(product.path()));
            assert!(dir.is_dir());
        }
        if let Ok(host_path) = std::env::var("PATH") {
            for entry in host_path.split(';').filter(|part| !part.is_empty()) {
                let host = PathBuf::from(entry);
                if dirs.iter().any(|dir| dir == &host) {
                    continue;
                }
                assert!(
                    !joined.contains(entry),
                    "host PATH entry must not leak into toolchain PATH: {entry}"
                );
            }
        }
        let with_system = {
            let mut all = dirs;
            all.push(PathBuf::from(r"C:\Windows\System32"));
            join_path_env(&all)
        };
        assert!(with_system.ends_with(r"C:\Windows\System32"));
    }
}
