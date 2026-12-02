//! Honor the launching job's lifecycle on Windows. Detaching the console by
//! itself does not detach a child from a job that terminates on handle close.
use std::{io, ptr};
use windows_sys::Win32::System::{
  JobObjects::{
    IsProcessInJob, JOB_OBJECT_LIMIT_BREAKAWAY_OK, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    JOB_OBJECT_LIMIT_SILENT_BREAKAWAY_OK, JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
    QueryInformationJobObject,
  },
  Threading::{CREATE_BREAKAWAY_FROM_JOB, CREATE_NEW_PROCESS_GROUP, DETACHED_PROCESS, GetCurrentProcess},
};

pub(crate) fn background_flags() -> Result<u32, String> {
  let mut in_job = 0;
  // SAFETY: the process pseudo-handle is valid for this process. Both output
  // buffers are local, correctly sized, and outlive their respective calls.
  unsafe {
    if IsProcessInJob(GetCurrentProcess(), ptr::null_mut(), &mut in_job) == 0 {
      return Err(format!(
        "Could not inspect the current Windows job: {}",
        io::Error::last_os_error()
      ));
    }
    if in_job == 0 {
      return flags_for_limits(0);
    }
    let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
    if QueryInformationJobObject(
      ptr::null_mut(),
      JobObjectExtendedLimitInformation,
      (&raw mut limits).cast(),
      size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
      ptr::null_mut(),
    ) == 0
    {
      return Err(format!(
        "Could not inspect Windows job limits: {}",
        io::Error::last_os_error()
      ));
    }
    flags_for_limits(limits.BasicLimitInformation.LimitFlags)
  }
}

fn flags_for_limits(limits: u32) -> Result<u32, String> {
  let flags = DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP;
  if limits & JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE == 0 || limits & JOB_OBJECT_LIMIT_SILENT_BREAKAWAY_OK != 0 {
    Ok(flags)
  } else if limits & JOB_OBJECT_LIMIT_BREAKAWAY_OK != 0 {
    Ok(flags | CREATE_BREAKAWAY_FROM_JOB)
  } else {
    Err("This Windows job terminates its children on close and prohibits independent processes. Start `tokn-session daemon` outside this job.".into())
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn background_launch_respects_job_lifetime_and_breakaway_policy() {
    let base = DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP;
    assert_eq!(flags_for_limits(0).unwrap(), base);
    assert_eq!(flags_for_limits(JOB_OBJECT_LIMIT_BREAKAWAY_OK).unwrap(), base);
    assert!(flags_for_limits(JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE).is_err());
    assert_eq!(
      flags_for_limits(JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE | JOB_OBJECT_LIMIT_BREAKAWAY_OK).unwrap(),
      base | CREATE_BREAKAWAY_FROM_JOB,
    );
    assert_eq!(
      flags_for_limits(JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE | JOB_OBJECT_LIMIT_SILENT_BREAKAWAY_OK).unwrap(),
      base,
    );
  }
}
