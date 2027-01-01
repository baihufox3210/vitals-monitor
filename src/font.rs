//! The HUD's own font, built into the binary so that every install looks the same.

use std::{
    ffi::{CString, c_char, c_int, c_void},
    fs::File,
    io::{self, Write},
    os::fd::{AsRawFd, FromRawFd, IntoRawFd},
};

const FONTS: [&[u8]; 2] = [
    include_bytes!("../assets/fonts/VitalsHUD-Medium.ttf"),
    include_bytes!("../assets/fonts/VitalsHUD-SemiBold.ttf"),
];

/// Adds the font for this process only. Call it before GTK draws any text. Without it the HUD
/// uses the next font in the stylesheet.
pub fn load() {
    if let Err(e) = try_load() {
        eprintln!("Cannot load the HUD font: {e}");
    }
}

fn try_load() -> Result<(), String> {
    type AddFile = unsafe extern "C" fn(*mut c_void, *const c_char) -> c_int;
    // Already in the process: Pango finds fonts through the same library.
    let lib =
        unsafe { libloading::Library::new("libfontconfig.so.1") }.map_err(|e| e.to_string())?;
    let add =
        unsafe { lib.get::<AddFile>(b"FcConfigAppFontAddFile") }.map_err(|e| e.to_string())?;
    for font in FONTS {
        let path = memory_file(font).map_err(|e| e.to_string())?;
        if unsafe { add(std::ptr::null_mut(), path.as_ptr()) } == 0 {
            return Err("fontconfig refused it".into());
        }
    }
    // The fonts live in fontconfig's state for as long as the process does.
    std::mem::forget(lib);
    Ok(())
}

/// Fontconfig and FreeType only take paths. This one exists in memory, and stays open because
/// they read it again whenever they need the font.
fn memory_file(data: &[u8]) -> io::Result<CString> {
    let fd = unsafe { libc::memfd_create(c"vitals-hud-font".as_ptr(), libc::MFD_CLOEXEC) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    let mut file = unsafe { File::from_raw_fd(fd) };
    file.write_all(data)?;
    let path = format!("/proc/self/fd/{}", file.as_raw_fd());
    let _ = file.into_raw_fd();
    Ok(CString::new(path)?)
}

#[cfg(test)]
mod tests {
    #[test]
    fn fontconfig_takes_the_built_in_font() {
        super::try_load().unwrap();
    }
}
