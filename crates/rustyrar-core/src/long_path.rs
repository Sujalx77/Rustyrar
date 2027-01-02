//! Paths of 260 characters and more on Windows.
//!
//! The standard library handles them, but `tempfile` gives the paths to the system as they are when
//! it renames a file, and that fails. So its folders and the new names come from here.

use std::borrow::Cow;
use std::io;
use std::path::Path;

/// The path in the `\\?\` form if it, or a temporary file in it, is too long without that. Other
/// paths stay as they are. The result is for system calls, and not to compare with other paths.
#[cfg(windows)]
pub(crate) fn long_path(path: &Path) -> io::Result<Cow<'_, Path>> {
    use std::ffi::OsString;
    use std::os::windows::ffi::{OsStrExt, OsStringExt};
    use std::path::{Component, Prefix};

    /// A whole path can have 259 characters, and the name of a temporary file needs some of them.
    const LONGEST: usize = 200;

    // The system changes nothing in a `\\?\` path, such as `/` to `\`, so that is done here.
    let full = std::path::absolute(path)?;
    let wide: Vec<u16> = full.as_os_str().encode_wide().collect();
    if wide.len() <= LONGEST {
        return Ok(Cow::Borrowed(path));
    }
    let Some(Component::Prefix(prefix)) = full.components().next() else {
        return Ok(Cow::Borrowed(path));
    };
    let (start, rest) = match prefix.kind() {
        Prefix::Disk(_) => (r"\\?\", &wide[..]),
        Prefix::UNC(..) => (r"\\?\UNC\", &wide[2..]),
        // It has such a form already.
        _ => return Ok(Cow::Borrowed(path)),
    };
    let mut long = OsString::from(start);
    long.push(OsString::from_wide(rest));
    Ok(Cow::Owned(long.into()))
}

#[cfg(not(windows))]
pub(crate) fn long_path(path: &Path) -> io::Result<Cow<'_, Path>> {
    Ok(Cow::Borrowed(path))
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;

    #[test]
    fn only_long_paths_change() {
        let long = "a".repeat(250);
        for (path, expected) in [
            (r"C:\a\b".to_owned(), r"C:\a\b".to_owned()),
            ("a/b".to_owned(), "a/b".to_owned()),
            (format!(r"C:\x\..\{long}/b"), format!(r"\\?\C:\{long}\b")),
            (format!(r"\\server\share\{long}"), format!(r"\\?\UNC\server\share\{long}")),
            (format!(r"\\?\C:\{long}"), format!(r"\\?\C:\{long}")),
            (format!(r"\\?\UNC\server\share\{long}"), format!(r"\\?\UNC\server\share\{long}")),
        ] {
            assert_eq!(long_path(Path::new(&path)).unwrap().as_os_str(), expected.as_str());
        }
        let relative = long_path(Path::new(&long)).unwrap().into_owned();
        assert!(relative.to_str().unwrap().starts_with(r"\\?\"));
        assert!(relative.ends_with(&long));
    }
}
