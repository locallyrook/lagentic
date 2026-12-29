use anyhow::{Context, Result};
use std::mem::{size_of, zeroed};
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use windows_sys::Win32::System::JobObjects::*;

/// Windows ends every process in the job when this is dropped, even if Lagentic itself crashes.
pub struct Job(OwnedHandle);

impl Job {
    pub fn holding(child: &tokio::process::Child) -> Result<Job> {
        let process = child.raw_handle().context("The process already ended")?;
        // SAFETY: both handles are valid here, and OwnedHandle takes sole ownership of the new one.
        unsafe {
            let handle = CreateJobObjectW(std::ptr::null(), std::ptr::null());
            if handle.is_null() {
                return Err(std::io::Error::last_os_error().into());
            }
            let job = Job(OwnedHandle::from_raw_handle(handle));
            job.limit(JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE)?;
            if AssignProcessToJobObject(handle, process) == 0 {
                return Err(std::io::Error::last_os_error().into());
            }
            Ok(job)
        }
    }

    /// Lets the processes outlive the job.
    pub fn release(self) {
        let _ = self.limit(0);
    }

    fn limit(&self, flags: u32) -> Result<()> {
        // SAFETY: the struct is plain data, and its size matches the information class.
        let ok = unsafe {
            let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = zeroed();
            info.BasicLimitInformation.LimitFlags = flags;
            let size = size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32;
            SetInformationJobObject(self.0.as_raw_handle(), JobObjectExtendedLimitInformation, (&raw const info).cast(), size)
        };
        if ok == 0 { Err(std::io::Error::last_os_error().into()) } else { Ok(()) }
    }
}
