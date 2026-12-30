use sha2::{Digest, Sha256};
use std::io;
use std::path::{Component, Path, PathBuf};

/// Strip Windows verbatim prefix (`\\?\` or `\\?\UNC\`) so paths stay usable
/// by Explorer, `os.startfile`, and display labels.
pub fn strip_verbatim_prefix(path: PathBuf) -> PathBuf {
    let s = path.to_string_lossy();
    if let Some(rest) = s.strip_prefix(r"\\?\UNC\") {
        PathBuf::from(format!(r"\\{rest}"))
    } else if let Some(rest) = s.strip_prefix(r"\\?\") {
        PathBuf::from(rest)
    } else {
        path
    }
}

/// Canonicalize an Indexed Folder path and remove any Windows verbatim prefix.
pub fn canonicalize_folder(path: &Path) -> io::Result<PathBuf> {
    std::fs::canonicalize(path).map(strip_verbatim_prefix)
}

/// Compute the deterministic 16-char lowercase hex Folder ID for a canonical path.
pub fn folder_id(canonical_path: &Path) -> String {
    let cleaned = strip_verbatim_prefix(canonical_path.to_path_buf());
    let mut normalized = cleaned.to_string_lossy().replace('\\', "/");
    while normalized.len() > 1 && normalized.ends_with('/') {
        // Preserve Windows drive root like "C:/"
        if normalized.len() == 3 && normalized.as_bytes()[1] == b':' {
            break;
        }
        normalized.pop();
    }
    if cfg!(windows) {
        normalized = normalized.to_ascii_lowercase();
    }

    let digest = Sha256::digest(normalized.as_bytes());
    let mut hex = String::with_capacity(16);
    for byte in &digest[..8] {
        use std::fmt::Write;
        let _ = write!(hex, "{byte:02x}");
    }
    hex
}

/// Resolve the OS app-data Index Store base directory (`%LOCALAPPDATA%\hanap\indexes`).
pub fn default_index_base_dir() -> PathBuf {
    if let Ok(override_dir) = std::env::var("HANAP_INDEX_BASE") {
        let trimmed = override_dir.trim();
        if !trimmed.is_empty() {
            return PathBuf::from(trimmed);
        }
    }
    dirs::data_local_dir()
        .unwrap_or_else(std::env::temp_dir)
        .join("hanap")
        .join("indexes")
}

/// Resolve the per-folder Index Store directory inside an explicit base directory.
pub fn index_store_dir_with_base(base: &Path, canonical_path: &Path) -> PathBuf {
    base.join(folder_id(canonical_path))
}

/// Resolve the per-folder Index Store directory under OS app-data (or `HANAP_INDEX_BASE`).
pub fn index_store_dir(canonical_path: &Path) -> PathBuf {
    index_store_dir_with_base(&default_index_base_dir(), canonical_path)
}

/// Compute a POSIX-normalized relative path (`/` separators) from `root` to `file`.
pub fn normalize_rel_path(root: &Path, file: &Path) -> Option<String> {
    let rel = file.strip_prefix(root).ok()?;
    let mut parts = Vec::new();
    for component in rel.components() {
        if let Component::Normal(os_str) = component {
            parts.push(os_str.to_string_lossy().into_owned());
        }
    }
    if parts.is_empty() {
        None
    } else {
        Some(parts.join("/"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strips_windows_verbatim_prefixes() {
        assert_eq!(
            strip_verbatim_prefix(PathBuf::from(r"\\?\C:\Users\Admin\Docs")),
            PathBuf::from(r"C:\Users\Admin\Docs")
        );
        assert_eq!(
            strip_verbatim_prefix(PathBuf::from(r"\\?\UNC\server\share\docs")),
            PathBuf::from(r"\\server\share\docs")
        );
        assert_eq!(
            strip_verbatim_prefix(PathBuf::from(r"C:\Plain\Path")),
            PathBuf::from(r"C:\Plain\Path")
        );
    }

    #[test]
    fn folder_id_is_deterministic_16_hex_and_normalizes_separators() {
        let a = folder_id(Path::new(r"C:\Docs\Cases\"));
        let b = folder_id(Path::new("C:/Docs/Cases"));
        assert_eq!(a.len(), 16);
        assert!(a.chars().all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase()));
        assert_eq!(a, b);

        #[cfg(windows)]
        {
            let lower = folder_id(Path::new(r"c:\docs\cases"));
            assert_eq!(a, lower);
        }

        let verbatim = folder_id(Path::new(r"\\?\C:\Docs\Cases"));
        assert_eq!(a, verbatim);

        let other = folder_id(Path::new(r"C:\Docs\Other"));
        assert_ne!(a, other);
    }

    #[test]
    fn normalize_rel_path_uses_posix_separators() {
        let root = Path::new("root");
        let file = root.join("contracts").join("2026").join("msa.pdf");
        assert_eq!(
            normalize_rel_path(root, &file).as_deref(),
            Some("contracts/2026/msa.pdf")
        );
        assert_eq!(normalize_rel_path(root, Path::new("other/msa.pdf")), None);
        assert_eq!(normalize_rel_path(root, root), None);
    }

    #[test]
    fn index_store_dir_is_isolated_outside_indexed_folder() {
        let base = Path::new("/app-data/hanap/indexes");
        let folder = Path::new("/user/docs/cases");
        let store = index_store_dir_with_base(base, folder);
        assert!(store.starts_with(base));
        assert!(!store.starts_with(folder));
        assert_eq!(store.file_name().unwrap().to_string_lossy(), folder_id(folder));
    }
}
