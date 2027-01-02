//! The bootstrap process owns a kill-on-close job. Only its AppContainer
//! child reads the script. Both use the same inherited protocol pipes.
use super::super::windows_profile::{PROFILE_ENV, wide};
use anda_core::BoxError;
use std::{
    ffi::{OsStr, OsString},
    io,
    mem::{size_of, size_of_val},
    os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle},
    ptr::{null, null_mut},
};
use windows_sys::Win32::{
    Foundation::{
        HANDLE, HANDLE_FLAG_INHERIT, INVALID_HANDLE_VALUE, SetHandleInformation, WAIT_OBJECT_0,
    },
    Networking::WinSock::{
        AF_INET, IN_ADDR, IN_ADDR_0, INVALID_SOCKET, IPPROTO_TCP, SOCK_STREAM, SOCKADDR_IN,
        SOCKET_ERROR, WSACleanup, WSADATA, WSAStartup, bind, closesocket, socket,
    },
    Security::{
        FreeSid, GetTokenInformation, Isolation::DeriveAppContainerSidFromAppContainerName, PSID,
        SECURITY_CAPABILITIES, TOKEN_QUERY, TokenIsAppContainer,
    },
    System::{Console::*, JobObjects::*, Threading::*},
};

fn checked(ok: i32) -> io::Result<()> {
    if ok == 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

pub(super) fn network_denied() -> bool {
    // WSAStartup can fail in an AppContainer. Handle its result before
    // attempting a loopback bind, just as the Unix probe does.
    unsafe {
        if WSAStartup(0x0202, &mut WSADATA::default()) != 0 {
            return true;
        }
        let handle = socket(AF_INET.into(), SOCK_STREAM, IPPROTO_TCP);
        let denied = if handle == INVALID_SOCKET {
            true
        } else {
            let address = SOCKADDR_IN {
                sin_family: AF_INET,
                sin_addr: IN_ADDR {
                    S_un: IN_ADDR_0 {
                        S_addr: u32::from_ne_bytes([127, 0, 0, 1]),
                    },
                },
                ..Default::default()
            };
            let result = bind(
                handle,
                std::ptr::from_ref(&address).cast(),
                size_of_val(&address) as i32,
            );
            closesocket(handle);
            result == SOCKET_ERROR
        };
        WSACleanup();
        denied
    }
}

struct Sid(PSID);
impl Drop for Sid {
    fn drop(&mut self) {
        unsafe {
            FreeSid(self.0);
        }
    }
}
struct Attributes(Vec<usize>);
impl Attributes {
    fn new(count: u32) -> io::Result<Self> {
        let mut bytes = 0;
        unsafe {
            InitializeProcThreadAttributeList(null_mut(), count, 0, &mut bytes);
        }
        let mut buf = vec![0usize; bytes.div_ceil(size_of::<usize>())];
        checked(unsafe {
            InitializeProcThreadAttributeList(buf.as_mut_ptr().cast(), count, 0, &mut bytes)
        })?;
        Ok(Self(buf))
    }
    // Windows borrows each value through CreateProcessW. All four values
    // below are local to the bootstrap and outlive the attribute list.
    fn add<T>(&mut self, key: u32, value: &T) -> io::Result<()> {
        checked(unsafe {
            UpdateProcThreadAttribute(
                self.0.as_mut_ptr().cast(),
                0,
                key as usize,
                std::ptr::from_ref(value).cast(),
                size_of_val(value),
                null_mut(),
                null_mut(),
            )
        })
    }
}
impl Drop for Attributes {
    fn drop(&mut self) {
        unsafe { DeleteProcThreadAttributeList(self.0.as_mut_ptr().cast()) }
    }
}

pub(super) fn enter(cpu_seconds: u64) -> Result<(), BoxError> {
    // Each successful Win32 call initializes the indicated output handle or
    // buffer. OwnedHandle closes acquired handles on every return path.
    unsafe {
        let mut token = null_mut();
        checked(OpenProcessToken(
            GetCurrentProcess(),
            TOKEN_QUERY,
            &mut token,
        ))?;
        let token = OwnedHandle::from_raw_handle(token);
        let mut confined = 0u32;
        let mut bytes = 0;
        checked(GetTokenInformation(
            token.as_raw_handle(),
            TokenIsAppContainer,
            (&mut confined as *mut u32).cast(),
            4,
            &mut bytes,
        ))?;
        if confined != 0 {
            let mut in_job = 0;
            checked(IsProcessInJob(GetCurrentProcess(), null_mut(), &mut in_job))?;
            if in_job == 0 {
                return Err("Code Mode worker is missing its job limits".into());
            }
            return Ok(());
        }
        let job = CreateJobObjectW(null(), null());
        if job.is_null() {
            return Err(io::Error::last_os_error().into());
        }
        let job = OwnedHandle::from_raw_handle(job);
        let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_PROCESS_TIME
            | JOB_OBJECT_LIMIT_PROCESS_MEMORY
            | JOB_OBJECT_LIMIT_ACTIVE_PROCESS
            | JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        limits.BasicLimitInformation.ActiveProcessLimit = 1;
        limits.BasicLimitInformation.PerProcessUserTimeLimit = (cpu_seconds as i64) * 10_000_000;
        limits.ProcessMemoryLimit = 256 * 1024 * 1024;
        checked(SetInformationJobObject(
            job.as_raw_handle(),
            JobObjectExtendedLimitInformation,
            std::ptr::from_ref(&limits).cast(),
            size_of_val(&limits) as u32,
        ))?;

        let profile =
            std::env::var_os(PROFILE_ENV).ok_or("missing Code Mode AppContainer profile")?;
        let moniker = wide(&profile);
        let mut sid = null_mut();
        let hr = DeriveAppContainerSidFromAppContainerName(moniker.as_ptr(), &mut sid);
        if hr < 0 {
            return Err(format!("AppContainer SID creation failed ({hr:#x})").into());
        }
        let sid = Sid(sid);
        let capabilities = SECURITY_CAPABILITIES {
            AppContainerSid: sid.0,
            ..Default::default()
        };
        let handles: [HANDLE; 3] = [
            GetStdHandle(STD_INPUT_HANDLE),
            GetStdHandle(STD_OUTPUT_HANDLE),
            GetStdHandle(STD_ERROR_HANDLE),
        ];
        let mut unique_handles = Vec::with_capacity(3);
        for h in handles {
            if !h.is_null() && h != INVALID_HANDLE_VALUE && !unique_handles.contains(&h) {
                checked(SetHandleInformation(
                    h,
                    HANDLE_FLAG_INHERIT,
                    HANDLE_FLAG_INHERIT,
                ))?;
                unique_handles.push(h);
            }
        }
        let job_list = [job.as_raw_handle()];
        let opt_out = 1u32; // PROCESS_CREATION_ALL_APPLICATION_PACKAGES_OPT_OUT (LPAC).
        let mut attributes = Attributes::new(4)?;
        attributes.add(PROC_THREAD_ATTRIBUTE_SECURITY_CAPABILITIES, &capabilities)?;
        checked(UpdateProcThreadAttribute(
            attributes.0.as_mut_ptr().cast(),
            0,
            PROC_THREAD_ATTRIBUTE_HANDLE_LIST as usize,
            unique_handles.as_ptr().cast(),
            unique_handles.len() * size_of::<HANDLE>(),
            null_mut(),
            null_mut(),
        ))?;
        attributes.add(PROC_THREAD_ATTRIBUTE_JOB_LIST, &job_list)?;
        attributes.add(
            PROC_THREAD_ATTRIBUTE_ALL_APPLICATION_PACKAGES_POLICY,
            &opt_out,
        )?;
        let mut startup = STARTUPINFOEXW::default();
        startup.StartupInfo.cb = size_of_val(&startup) as u32;
        startup.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
        [
            startup.StartupInfo.hStdInput,
            startup.StartupInfo.hStdOutput,
            startup.StartupInfo.hStdError,
        ] = handles;
        startup.lpAttributeList = attributes.0.as_mut_ptr().cast();
        let application = wide(std::env::current_exe()?.as_os_str());
        let mut command = wide(OsStr::new(&format!("anda {}", super::super::worker::ARG)));
        // CreateProcessW resolves the AppContainer's storage from LOCALAPPDATA.
        // Forward the bounded allocator and CPU limit settings into the confined child.
        let local_app_data =
            std::env::var_os("LOCALAPPDATA").ok_or("LOCALAPPDATA is required for AppContainer")?;
        let mut env = Vec::new();
        let mut push_env = |key: &str, val: &OsStr| {
            let mut entry = OsString::from(key);
            entry.push("=");
            entry.push(val);
            env.extend(wide(&entry));
        };
        push_env("LOCALAPPDATA", &local_app_data);
        push_env(super::super::worker::ALLOCATOR_OPTION, OsStr::new("1"));
        push_env(
            super::super::worker::CPU_LIMIT_ENV,
            OsStr::new(&cpu_seconds.to_string()),
        );
        env.push(0);
        let mut info = PROCESS_INFORMATION::default();
        checked(CreateProcessW(
            application.as_ptr(),
            command.as_mut_ptr(),
            null(),
            null(),
            1,
            EXTENDED_STARTUPINFO_PRESENT | CREATE_NO_WINDOW | CREATE_UNICODE_ENVIRONMENT,
            env.as_ptr().cast(),
            null(),
            &startup.StartupInfo,
            &mut info,
        ))
        .map_err(|err| format!("CreateProcessW for the Code Mode AppContainer: {err}"))?;
        let child = OwnedHandle::from_raw_handle(info.hProcess);
        drop(OwnedHandle::from_raw_handle(info.hThread));
        if WaitForSingleObject(child.as_raw_handle(), INFINITE) != WAIT_OBJECT_0 {
            return Err(io::Error::last_os_error().into());
        }
        let mut code = 0;
        checked(GetExitCodeProcess(child.as_raw_handle(), &mut code))?;
        std::process::exit(code as i32)
    }
}
