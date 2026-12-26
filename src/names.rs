//! Names typed for a file: what Windows allows, the extension kept.

use std::path::Path;

use crate::silentium::files::checked_name;

/// The file name for what was typed; a name without an extension gets the one the file has now.
pub fn typed(typed: &str, extension: Option<&str>) -> Result<String, String> {
    let name = checked_name(typed)?;
    match extension {
        Some(extension) if Path::new(&name).extension().is_none() && !name.starts_with('.') => checked_name(&format!("{name}.{extension}")),
        _ => Ok(name),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn typed_names_fit_windows() {
        assert_eq!(typed(" Заметки ", Some("txt")).unwrap(), "Заметки.txt");
        assert_eq!(typed("план.md", Some("txt")).unwrap(), "план.md");
        assert_eq!(typed(".gitignore", Some("txt")).unwrap(), ".gitignore");
        assert_eq!(typed("Makefile", None).unwrap(), "Makefile");
        assert_eq!(typed("точка.", Some("txt")).unwrap(), "точка.txt");
        for bad in ["", "  ", "..", "a/b", "a:b", "что?", "con", "NUL.txt", "com1", "LPT9.md"] {
            assert!(typed(bad, Some("txt")).is_err(), "{bad:?}");
        }
        assert!(typed("console", None).is_ok());
        assert!(typed(&"я".repeat(300), None).is_err());
    }
}
