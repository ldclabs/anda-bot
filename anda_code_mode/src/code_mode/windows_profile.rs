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
/// Fixed slot names bound the number of AppContainer profiles on disk/registry
/// across daemon restarts, instead of accumulating random XID profiles forever.
const MAX_FIXED_SLOTS: usize = 8;
const HRESULT_ALREADY_EXISTS: i32 = 0x8007_00B7_u32 as i32;

struct SlotPool {
    /// Fixed slot indices `0..MAX_FIXED_SLOTS` currently available for reuse.
    free_slots: Vec<usize>,
    initialized: bool,
}

static PROFILE_POOL: Mutex<SlotPool> = Mutex::new(SlotPool {
    free_slots: Vec::new(),
    initialized: false,
});

pub(super) fn wide(value: &OsStr) -> Vec<u16> {
    value.encode_wide().chain(Some(0)).collect()
}

fn ensure_profile_moniker(name: &str) -> Result<(), BoxError> {
    let moniker = wide(OsStr::new(name));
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
    if hr >= 0 {
        unsafe { FreeSid(sid) };
        return Ok(());
    }
    if hr == HRESULT_ALREADY_EXISTS {
        return Ok(());
    }
    Err(format!("creating Code Mode AppContainer profile failed ({hr:#x})").into())
}

fn delete_profile_moniker(name: &str) {
    let moniker = wide(OsStr::new(name));
    let hr = unsafe { DeleteAppContainerProfile(moniker.as_ptr()) };
    if hr < 0 {
        log::warn!("removing Code Mode AppContainer profile failed ({hr:#x})");
    }
}

fn checkout_slot() -> (String, Option<usize>) {
    let mut pool = PROFILE_POOL.lock();
    if !pool.initialized {
        pool.free_slots = (0..MAX_FIXED_SLOTS).rev().collect();
        pool.initialized = true;
    }
    if let Some(slot) = pool.free_slots.pop() {
        (format!("Anda.CodeMode.Slot{slot}"), Some(slot))
    } else {
        (format!("Anda.CodeMode.{}", ic_auth_types::Xid::new()), None)
    }
}

/// Reusable AppContainer profile handle. Up to `MAX_FIXED_SLOTS` deterministic
/// slot profiles are reused across runs and restarts so registry entries do not
/// accumulate; overflow profiles beyond the fixed slots are deleted on drop.
pub struct Profile {
    name: Option<String>,
    slot: Option<usize>,
}

impl Profile {
    pub fn create() -> Result<Self, BoxError> {
        let (name, slot) = checkout_slot();
        if let Err(err) = ensure_profile_moniker(&name) {
            if let Some(slot) = slot {
                PROFILE_POOL.lock().free_slots.push(slot);
            }
            return Err(err);
        }
        Ok(Self {
            name: Some(name),
            slot,
        })
    }

    pub async fn acquire_async() -> Result<Self, BoxError> {
        let (name, slot) = checkout_slot();
        let ensure_name = name.clone();
        let res = tokio::task::spawn_blocking(move || ensure_profile_moniker(&ensure_name))
            .await
            .map_err(|err| -> BoxError { err.to_string().into() })?;
        if let Err(err) = res {
            if let Some(slot) = slot {
                PROFILE_POOL.lock().free_slots.push(slot);
            }
            return Err(err);
        }
        Ok(Self {
            name: Some(name),
            slot,
        })
    }

    pub fn configure(&self, command: &mut Command) {
        if let Some(name) = &self.name {
            command.env(PROFILE_ENV, name);
        }
        if let Some(local_app_data) = std::env::var_os("LOCALAPPDATA") {
            command.env("LOCALAPPDATA", local_app_data);
        }
    }
}

impl Drop for Profile {
    fn drop(&mut self) {
        let Some(name) = self.name.take() else {
            return;
        };
        if let Some(slot) = self.slot.take() {
            PROFILE_POOL.lock().free_slots.push(slot);
            return;
        }
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn_blocking(move || delete_profile_moniker(&name));
        } else {
            delete_profile_moniker(&name);
        }
    }
}
