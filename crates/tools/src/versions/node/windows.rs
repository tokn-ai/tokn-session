use super::valid_version;
use std::{ffi::c_void, os::windows::ffi::OsStrExt, path::Path, ptr};
use windows_sys::{
  Win32::Storage::FileSystem::{GetFileVersionInfoSizeW, GetFileVersionInfoW, VerQueryValueW},
  core::{PCWSTR, w},
};

/// Official node.exe releases include a Unicode US-English version resource.
/// ProductVersion preserves any release tag that the numeric fixed fields omit.
pub(super) fn product_version(path: &Path) -> Option<String> {
  let path: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
  // SAFETY: the absolute path is a terminated UTF-16 buffer. The handle is optional.
  let size = unsafe { GetFileVersionInfoSizeW(path.as_ptr(), ptr::null_mut()) };
  if size == 0 || u64::from(size) > super::super::METADATA_LIMIT {
    return None;
  }
  let mut buffer = vec![0u32; (size as usize).div_ceil(4)];
  // SAFETY: buffer is DWORD-aligned and has at least the requested size in bytes.
  if unsafe { GetFileVersionInfoW(path.as_ptr(), 0, size, buffer.as_mut_ptr().cast()) } == 0 {
    return None;
  }
  if string_value(&buffer, w!("\\StringFileInfo\\040904b0\\ProductName"))? != "Node.js" {
    return None;
  }
  valid_version(string_value(&buffer, w!("\\StringFileInfo\\040904b0\\ProductVersion"))?)
}

fn string_value(buffer: &[u32], key: PCWSTR) -> Option<String> {
  let mut value: *mut c_void = ptr::null_mut();
  let mut length = 0;
  // SAFETY: buffer is from GetFileVersionInfoW, key is a static terminated
  // resource query, and both output pointers are valid for the call.
  if unsafe { VerQueryValueW(buffer.as_ptr().cast(), key, &mut value, &mut length) } == 0 {
    return None;
  }
  let value = value.cast::<u16>();
  let length = length as usize;
  let offset = (value as usize).checked_sub(buffer.as_ptr() as usize)?;
  if length == 0
    || length > 129
    || !value.is_aligned()
    || offset.checked_add(length * 2)? > std::mem::size_of_val(buffer)
  {
    return None;
  }
  // SAFETY: VerQueryValueW returns UTF-16 within its input buffer. Checked its
  // range and alignment above; buffer lives until the conversion finishes.
  let chars = unsafe { std::slice::from_raw_parts(value, length) };
  String::from_utf16(chars.strip_suffix(&[0])?).ok()
}
