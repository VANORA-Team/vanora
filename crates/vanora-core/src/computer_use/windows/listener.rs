//! Local transport from a registered runtime to its interactive desktop helper.

use std::{
    fs::{File, OpenOptions},
    future::Future,
    io,
    mem::size_of,
    os::windows::{
        fs::OpenOptionsExt,
        io::{AsRawHandle, FromRawHandle, OwnedHandle},
    },
    path::Path,
    pin::{Pin, pin},
    process::Stdio,
    time::Duration,
};

use crate::protocol::computer_use::{
    WINDOWS_DESKTOP_PIPE_CLIENT_ACCESS, valid_windows_desktop_sid, windows_desktop_pipe_path,
};
use anyhow::{Context, Result, bail, ensure};
use tokio::{
    io::{copy, sink, split},
    net::windows::named_pipe::{NamedPipeServer, PipeMode, ServerOptions},
    process::Command,
    time::timeout,
};
use windows::{
    Win32::{
        Foundation::{
            ERROR_NO_DATA, ERROR_NOT_FOUND, ERROR_PIPE_NOT_CONNECTED, HANDLE, HLOCAL, LocalFree,
        },
        Security::{
            Authorization::{
                ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW,
                SDDL_REVISION_1,
            },
            GetTokenInformation, PSECURITY_DESCRIPTOR, PSID, SECURITY_ATTRIBUTES, TOKEN_QUERY,
            TOKEN_USER, TokenUser,
        },
        System::{
            IO::CancelIoEx,
            Pipes::GetNamedPipeClientSessionId,
            RemoteDesktop::ProcessIdToSessionId,
            Threading::{CREATE_NO_WINDOW, GetCurrentProcess, OpenProcessToken},
        },
    },
    core::{PCWSTR, PWSTR},
};

const HELPER_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(5);

/// Listen in the interactive login for the explicitly registered Windows runtime.
pub async fn listen_registered_windows_helper(
    executable: &Path,
    name: &str,
    runtime_sid: &str,
    runtime_session: u32,
    allow_control: bool,
    allow_clipboard_write: bool,
) -> Result<()> {
    let path = windows_desktop_pipe_path(name).context("invalid Windows desktop listener name")?;
    ensure!(
        valid_windows_desktop_sid(runtime_sid),
        "the registered Windows runtime SID must be canonical"
    );
    ensure!(
        !allow_clipboard_write || allow_control,
        "registered clipboard writes require desktop control"
    );
    ensure!(
        executable.is_absolute(),
        "the installed helper path must be absolute"
    );
    // Fail before registration when this process is running outside the graphical login.
    super::interactive_desktop()?;
    let owner = current_user_sid()?;
    let desktop_session = current_session()?;
    ensure!(
        desktop_session != 0,
        "the Windows desktop listener must run in a graphical login session"
    );
    let mut pipe = create_pipe(&path, &owner, runtime_sid)?;
    let mut shutdown = pin!(tokio::signal::ctrl_c());
    eprintln!("Listening for the registered Windows desktop runtime on {path}");
    eprintln!("Windows desktop helper SID {owner}, login session {desktop_session}");

    loop {
        let accepted = tokio::select! {
            biased;
            signal = &mut shutdown => return signal.context("wait for Windows desktop listener shutdown"),
            accepted = pipe.connect() => accepted,
        };
        match accepted {
            Ok(()) => {}
            Err(error) if error.raw_os_error() == Some(ERROR_NO_DATA.0 as i32) => {
                disconnect(&pipe)?;
                continue;
            }
            Err(error) => return Err(error).context("accept registered Windows desktop runtime"),
        }
        if !client_session(&pipe).is_ok_and(|session| session == runtime_session) {
            disconnect(&pipe)?;
            continue;
        }
        let outcome = proxy_connection(
            &mut pipe,
            executable,
            &owner,
            allow_control,
            allow_clipboard_write,
            shutdown.as_mut(),
        )
        .await;
        disconnect(&pipe)?;
        if outcome? {
            return Ok(());
        }
    }
}

fn create_pipe(path: &str, owner: &str, runtime_sid: &str) -> Result<NamedPipeServer> {
    let sddl =
        format!("O:{owner}D:P(A;;0x{WINDOWS_DESKTOP_PIPE_CLIENT_ACCESS:08x};;;{runtime_sid})");
    let wide: Vec<u16> = sddl.encode_utf16().chain([0]).collect();
    let mut descriptor = PSECURITY_DESCRIPTOR::default();
    unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            PCWSTR(wide.as_ptr()),
            SDDL_REVISION_1,
            &mut descriptor,
            None,
        )
    }
    .context("build the registered Windows desktop pipe security descriptor")?;
    let _descriptor = LocalAllocation(HLOCAL(descriptor.0));
    let mut attributes = SECURITY_ATTRIBUTES {
        nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: descriptor.0,
        ..Default::default()
    };
    // Keep the original instance open across clients so another process cannot replace its name.
    unsafe {
        ServerOptions::new()
            .pipe_mode(PipeMode::Byte)
            .reject_remote_clients(true)
            .first_pipe_instance(true)
            .max_instances(1)
            .create_with_security_attributes_raw(path, std::ptr::from_mut(&mut attributes).cast())
    }
    .context("create the local registered Windows desktop pipe")
}

fn current_user_sid() -> Result<String> {
    let mut handle = HANDLE::default();
    unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut handle) }
        .context("open the Windows desktop listener identity")?;
    let token_handle = unsafe { OwnedHandle::from_raw_handle(handle.0) };
    let token = HANDLE(token_handle.as_raw_handle());
    let mut needed = 0;
    let _ = unsafe { GetTokenInformation(token, TokenUser, None, 0, &mut needed) };
    ensure!(
        needed as usize >= size_of::<TOKEN_USER>(),
        "the Windows listener identity has no user SID"
    );
    let mut storage = vec![0_usize; (needed as usize).div_ceil(size_of::<usize>())];
    unsafe {
        GetTokenInformation(
            token,
            TokenUser,
            Some(storage.as_mut_ptr().cast()),
            needed,
            &mut needed,
        )
    }
    .context("read the Windows desktop listener user SID")?;
    let user = unsafe { &*storage.as_ptr().cast::<TOKEN_USER>() };
    sid_string(user.User.Sid)
}

fn sid_string(raw_sid: PSID) -> Result<String> {
    let mut sid = PWSTR::null();
    unsafe { ConvertSidToStringSidW(raw_sid, &mut sid) }
        .context("encode the Windows desktop listener user SID")?;
    let _sid = LocalAllocation(HLOCAL(sid.0.cast()));
    unsafe { sid.to_string() }.context("decode the Windows desktop listener user SID")
}

fn current_session() -> Result<u32> {
    let mut session = 0;
    unsafe { ProcessIdToSessionId(std::process::id(), &mut session) }
        .context("identify the Windows desktop listener login session")?;
    Ok(session)
}

fn client_session(pipe: &NamedPipeServer) -> Result<u32> {
    let mut session = 0;
    unsafe { GetNamedPipeClientSessionId(HANDLE(pipe.as_raw_handle()), &mut session) }
        .context("identify the registered Windows runtime session")?;
    Ok(session)
}

fn disconnect(pipe: &NamedPipeServer) -> Result<()> {
    match pipe.disconnect() {
        Ok(()) => Ok(()),
        Err(error) if error.raw_os_error() == Some(ERROR_PIPE_NOT_CONNECTED.0 as i32) => Ok(()),
        Err(error) => Err(error).context("disconnect the registered Windows desktop runtime"),
    }
}

fn open_pipe_file(path: &str, access: u32) -> io::Result<File> {
    OpenOptions::new()
        .access_mode(access)
        .share_mode(0)
        .open(path)
}

async fn helper_pipe(owner: &str) -> Result<(NamedPipeServer, File)> {
    let name = format!("stdio-{}", uuid::Uuid::new_v4().simple());
    let path = windows_desktop_pipe_path(&name).context("build the private helper pipe name")?;
    let server =
        create_pipe(&path, owner, owner).context("create a private Windows helper pipe")?;
    let file = open_pipe_file(&path, WINDOWS_DESKTOP_PIPE_CLIENT_ACCESS)
        .context("open the private Windows helper pipe for inherited stdio")?;
    server
        .connect()
        .await
        .context("connect the private Windows helper pipe")?;
    Ok((server, file))
}

fn close_helper_input(pipe: NamedPipeServer) -> Result<()> {
    // Mio keeps pending writes alive after drop. Cancel them before closing
    // the server so the child's synchronous stdin sees EOF without a drain.
    match unsafe { CancelIoEx(HANDLE(pipe.as_raw_handle()), None) } {
        Ok(()) => Ok(()),
        Err(error) if error.code() == ERROR_NOT_FOUND.to_hresult() => Ok(()),
        Err(error) => Err(error).context("cancel pending writes to the Windows desktop helper"),
    }
}

async fn proxy_connection(
    pipe: &mut NamedPipeServer,
    executable: &Path,
    owner: &str,
    allow_control: bool,
    allow_clipboard_write: bool,
    mut shutdown: Pin<&mut impl Future<Output = io::Result<()>>>,
) -> Result<bool> {
    let (mut to_helper, helper_stdin) = helper_pipe(owner).await?;
    let (mut from_helper, helper_stdout) = helper_pipe(owner).await?;
    let mut command = Command::new(executable);
    command
        .args(["computer-use", "helper", "--registered"])
        .creation_flags(CREATE_NO_WINDOW.0)
        .stdin(Stdio::from(helper_stdin))
        .stdout(Stdio::from(helper_stdout))
        .stderr(Stdio::null())
        .kill_on_drop(true);
    if allow_control {
        command.arg("--allow-control");
    }
    if allow_clipboard_write {
        command.arg("--allow-clipboard-write");
    }
    let mut child = command
        .spawn()
        .context("start the installed Windows desktop helper")?;
    // The command owns the original stdio handles after duplicating them into the child.
    drop(command);
    let outcome = {
        let (mut from_client, mut to_client) = split(pipe);
        tokio::select! {
            biased;
            signal = shutdown.as_mut() => signal.map(|()| true),
            _ = copy(&mut from_client, &mut to_helper) => Ok(false),
            _ = copy(&mut from_helper, &mut to_client) => Ok(false),
        }
    };
    let input_closed = close_helper_input(to_helper);
    // Keep reading until the child can deliver its last reply and finish releasing input.
    let mut discarded = sink();
    let settled = timeout(HELPER_SHUTDOWN_TIMEOUT, async {
        tokio::join!(child.wait(), copy(&mut from_helper, &mut discarded))
    })
    .await;
    let (exited, drained) = match settled {
        Ok(settled) => settled,
        Err(_) => {
            child
                .start_kill()
                .context("terminate the Windows desktop helper after unconfirmed input cleanup")?;
            bail!(
                "The Windows desktop helper did not shut down before the input cleanup deadline."
            );
        }
    };
    let status = exited.context("wait for the registered Windows desktop helper to exit")?;
    ensure!(
        status.success(),
        "The Windows desktop helper exited with {status} before confirming input cleanup."
    );
    input_closed?;
    drained.context("drain the registered Windows desktop helper output")?;
    outcome.context("wait for Windows desktop listener shutdown")
}

struct LocalAllocation(HLOCAL);

impl Drop for LocalAllocation {
    fn drop(&mut self) {
        let _ = unsafe { LocalFree(Some(self.0)) };
    }
}

#[cfg(test)]
mod tests {
    use std::io::{Read, Write};

    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use windows::Win32::{
        Foundation::{ERROR_ACCESS_DENIED, ERROR_PIPE_BUSY},
        Security::{
            Authorization::{
                BuildTrusteeWithSidW, GetEffectiveRightsFromAclW, GetSecurityInfo, SE_FILE_OBJECT,
                TRUSTEE_W,
            },
            DACL_SECURITY_INFORMATION, OWNER_SECURITY_INFORMATION,
        },
        System::Pipes::GetNamedPipeServerSessionId,
    };

    use super::*;

    #[tokio::test]
    async fn registered_pipe_enforces_access_and_identifies_both_sessions() -> Result<()> {
        const FILE_CREATE_PIPE_INSTANCE: u32 = 0x4;
        const NULL_SID: &str = "S-1-0-0";
        const WAIT: Duration = Duration::from_secs(2);

        let name = format!("test-{}", uuid::Uuid::new_v4().simple());
        let path = windows_desktop_pipe_path(&name).unwrap();
        let owner = current_user_sid()?;
        let session = current_session()?;
        let denied = create_pipe(&path, &owner, NULL_SID)?;
        assert_eq!(
            open_pipe_file(&path, WINDOWS_DESKTOP_PIPE_CLIENT_ACCESS)
                .unwrap_err()
                .raw_os_error(),
            Some(ERROR_ACCESS_DENIED.0 as i32)
        );
        drop(denied);

        let mut server = create_pipe(&path, &owner, &owner)?;
        assert!(create_pipe(&path, &owner, &owner).is_err());
        let mut client = open_pipe_file(&path, WINDOWS_DESKTOP_PIPE_CLIENT_ACCESS)?;
        timeout(WAIT, server.connect()).await??;
        assert_eq!(client_session(&server)?, session);
        let handle = HANDLE(client.as_raw_handle());
        let mut server_session = u32::MAX;
        unsafe { GetNamedPipeServerSessionId(handle, &mut server_session) }?;
        assert_eq!(server_session, session);

        let mut pipe_owner = PSID::default();
        let mut dacl = std::ptr::null_mut();
        let mut descriptor = PSECURITY_DESCRIPTOR::default();
        let status = unsafe {
            GetSecurityInfo(
                handle,
                SE_FILE_OBJECT,
                OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION,
                Some(&mut pipe_owner),
                None,
                Some(&mut dacl),
                None,
                Some(&mut descriptor),
            )
        };
        let _descriptor = LocalAllocation(HLOCAL(descriptor.0));
        status.ok()?;
        assert_eq!(sid_string(pipe_owner)?, owner);
        assert!(!dacl.is_null());
        // The server-instance permission is checked by CreateNamedPipe. Inspect
        // the client's actual DACL rights while the descriptor is still live.
        let mut trustee = TRUSTEE_W::default();
        let mut client_access = 0;
        unsafe {
            BuildTrusteeWithSidW(&mut trustee, Some(pipe_owner));
            GetEffectiveRightsFromAclW(dacl, &trustee, &mut client_access)
        }
        .ok()?;
        assert_eq!(
            client_access & WINDOWS_DESKTOP_PIPE_CLIENT_ACCESS,
            WINDOWS_DESKTOP_PIPE_CLIENT_ACCESS
        );
        assert_eq!(client_access & FILE_CREATE_PIPE_INSTANCE, 0);
        assert_eq!(
            open_pipe_file(&path, WINDOWS_DESKTOP_PIPE_CLIENT_ACCESS)
                .unwrap_err()
                .raw_os_error(),
            Some(ERROR_PIPE_BUSY.0 as i32)
        );

        client.write_all(b"request")?;
        let mut request = [0; 7];
        timeout(WAIT, server.read_exact(&mut request)).await??;
        assert_eq!(&request, b"request");
        timeout(WAIT, server.write_all(b"reply")).await??;
        let mut reply = [0; 5];
        client.read_exact(&mut reply)?;
        assert_eq!(&reply, b"reply");
        drop(client);
        disconnect(&server)?;
        assert!(create_pipe(&path, &owner, &owner).is_err());
        let (accepted, next) = tokio::join!(
            biased;
            timeout(WAIT, server.connect()),
            async { open_pipe_file(&path, WINDOWS_DESKTOP_PIPE_CLIENT_ACCESS) },
        );
        accepted??;
        let next = next?;
        assert_eq!(client_session(&server)?, session);
        drop(next);
        disconnect(&server)?;
        Ok(())
    }

    #[tokio::test]
    async fn private_helper_pipe_closes_input_with_a_pending_write() -> Result<()> {
        let owner = current_user_sid()?;
        let (mut to_helper, mut helper_stdin) = helper_pipe(&owner).await?;
        let (mut from_helper, mut helper_stdout) = helper_pipe(&owner).await?;
        let input = vec![0; 2 * 1024 * 1024];
        timeout(HELPER_SHUTDOWN_TIMEOUT, to_helper.write_all(&input)).await??;

        close_helper_input(to_helper)?;
        let (finished, drained) = tokio::sync::oneshot::channel();
        std::thread::spawn(move || {
            let result = io::copy(&mut helper_stdin, &mut io::sink()).and_then(|bytes| {
                helper_stdout.write_all(b"released")?;
                Ok(bytes)
            });
            let _ = finished.send(result);
        });

        let mut response = [0; 8];
        timeout(
            HELPER_SHUTDOWN_TIMEOUT,
            from_helper.read_exact(&mut response),
        )
        .await??;
        let bytes = timeout(HELPER_SHUTDOWN_TIMEOUT, drained).await???;
        assert_eq!(&response, b"released");
        assert!(bytes < input.len() as u64);
        Ok(())
    }
}
