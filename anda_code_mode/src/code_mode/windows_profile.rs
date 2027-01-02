use anda_core::BoxError;
use parking_lot::Mutex;
use std::{
    ffi::OsStr,
    os::windows::ffi::OsStrExt,
    process::Command,
    ptr::{null, null_mut},
};
use windows_sys::Win32::Security::{
    FreeSid,
    Isolation::{CreateAppContainerProfile, DeleteAppContainerProfile},
};

pub(super) const PROFILE_ENV: &str = "ANDA_CODE_MODE_PROFILE";
const MAX_POOLED_PROFILES: usize = 8;
static PROFILE_POOL: Mutex<Vec<String>> = Mutex::new(Vec::new());

pub(super) fn wide(value: &OsStr) -> Vec<u16> {
    value.encode_wide().chain(Some(0)).collect()
}

fn create_profile_moniker() -> Result<String, BoxError> {
    let name = format!("Anda.CodeMode.{}", ic_auth_types::Xid::new());
    let moniker = wide(OsStr::new(&name));
    let mut sid = null_mut();
    let hr = unsafe {
        CreateAppContainerProfile(
            moniker.as_ptr(),
            moniker.as_ptr(),
            moniker.as_ptr(),
            null(),
            0,
            &mut sid,
        )
    };
    if hr < 0 {
        return Err(format!("creating Code Mode AppContainer profile failed ({hr:#x})").into());
    }
    unsafe { FreeSid(sid) };
    Ok(name)
}

fn delete_profile_moniker(name: &str) {
    let moniker = wide(OsStr::new(name));
    let hr = unsafe { DeleteAppContainerProfile(moniker.as_ptr()) };
    if hr < 0 {
        log::warn!("removing Code Mode AppContainer profile failed ({hr:#x})");
    }
}

/// Reusable AppContainer profile handle. Profiles are recycled in a small
/// bounded pool and created/deleted off async worker threads when acquired via
/// [`Profile::acquire_async`].
pub struct Profile(Option<String>);

impl Profile {
    pub fn create() -> Result<Self, BoxError> {
        if let Some(reused) = PROFILE_POOL.lock().pop() {
            return Ok(Self(Some(reused)));
        }
        create_profile_moniker().map(|name| Self(Some(name)))
    }

    pub async fn acquire_async() -> Result<Self, BoxError> {
        if let Some(reused) = PROFILE_POOL.lock().pop() {
            return Ok(Self(Some(reused)));
        }
        let name = tokio::task::spawn_blocking(create_profile_moniker)
            .await
            .map_err(|err| -> BoxError { err.to_string().into() })??;
        Ok(Self(Some(name)))
    }

    pub fn configure(&self, command: &mut Command) {
        if let Some(name) = &self.0 {
            command.env(PROFILE_ENV, name);
        }
        if let Some(local_app_data) = std::env::var_os("LOCALAPPDATA") {
            command.env("LOCALAPPDATA", local_app_data);
        }
    }
}

impl Drop for Profile {
    fn drop(&mut self) {
        let Some(name) = self.0.take() else {
            return;
        };
        let mut pool = PROFILE_POOL.lock();
        if pool.len() < MAX_POOLED_PROFILES {
            pool.push(name);
            return;
        }
        drop(pool);
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn_blocking(move || delete_profile_moniker(&name));
        } else {
            delete_profile_moniker(&name);
        }
    }
}
