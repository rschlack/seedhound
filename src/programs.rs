//! Recognises files that Windows runs when they are opened, so the user can be asked first.

/// Programs, installers, scripts, code libraries and shortcuts that can start them.
const PROGRAM: &[&str] = &[
    // Programs and code they load
    "exe",
    "com",
    "scr",
    "pif",
    "cpl",
    "dll",
    "ocx",
    "sys",
    "drv",
    "xll",
    "gadget",
    // Installers
    "msi",
    "msp",
    "mst",
    "msix",
    "msixbundle",
    "appx",
    "appxbundle",
    "appinstaller",
    "application",
    "appref-ms",
    "diagcab",
    // Scripts
    "bat",
    "cmd",
    "ps1",
    "psm1",
    "psd1",
    "ps1xml",
    "psc1",
    "vb",
    "vbs",
    "vbe",
    "js",
    "jse",
    "ws",
    "wsf",
    "wsh",
    "wsc",
    "sct",
    "hta",
    "jar",
    "jnlp",
    "py",
    "pyw",
    "pyz",
    // Files that run commands or change Windows settings when opened
    "lnk",
    "scf",
    "reg",
    "inf",
    "msc",
    "chm",
    "hlp",
    "settingcontent-ms",
    "library-ms",
];

/// True when Windows would run a file with this name. Only the real extension counts, so
/// "Film.mp4.exe" is a program and "Film.exe.mp4" is not.
pub fn is_program(path: &str) -> bool {
    let name = path.rsplit(['/', '\\']).next().unwrap_or(path);
    // Windows drops dots and spaces at the end: "setup.exe. " is saved as "setup.exe".
    let name = name.trim_end_matches(|c: char| c == '.' || c.is_whitespace());
    name.rsplit_once('.').is_some_and(|(_, ext)| PROGRAM.contains(&ext.to_lowercase().as_str()))
}

/// How a program is listed, and how the user's answer about it is remembered. Agreeing to a
/// torrent whose program is skipped is not agreeing to download that program later.
pub fn label(path: &str, wanted: bool) -> String {
    if wanted { path.to_owned() } else { format!("{path}{SKIPPED}") }
}

pub const SKIPPED: &str = " (skipped)";

/// The name without invisible characters, some of which can make "exe.mp4" out of "4pm.exe".
pub fn shown(path: &str) -> String {
    let hidden = |c: char| {
        c.is_control() || matches!(c, '\u{200b}'..='\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2060}'..='\u{2069}')
    };
    path.chars().filter(|c| !hidden(*c)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recognises_programs() {
        for p in [
            "setup.exe",
            "A/B/SETUP.EXE",
            "Film.mp4.exe",
            "Film.mp4      .scr",
            "setup.exe.",
            "setup.exe . ",
            "a.msi",
            "a.bat",
            "a.ps1",
            "a.lnk",
            "dir\\a.vbs",
            ".exe",
            "Film\u{202e}4pm.exe",
        ] {
            assert!(is_program(p), "{p:?}");
        }
        for p in ["Film.mp4", "Film.exe.mp4", "setup.exe/readme.txt", "exe", "Song.flac", "Book.epub", "a.zip", ""] {
            assert!(!is_program(p), "{p:?}");
        }
    }

    #[test]
    fn shows_names_without_tricks() {
        assert_eq!(shown("Film\u{202e}4pm.exe"), "Film4pm.exe");
        assert_eq!(shown("Фильм é.exe"), "Фильм é.exe");
    }
}
