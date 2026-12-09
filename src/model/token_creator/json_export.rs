//! Validation of a typed contract JSON export destination.

use std::path::Path;

/// A destination must be a full path; a relative or `~` path would resolve against
/// the application's working directory instead of the folder the user means.
pub fn is_complete_export_path(path: &Path) -> bool {
    path.is_absolute()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn token_json_export_path_requires_a_full_path() {
        assert!(!is_complete_export_path(Path::new("contract.json")));
        assert!(!is_complete_export_path(Path::new("~/contract.json")));
        assert!(!is_complete_export_path(Path::new("")));
        assert!(is_complete_export_path(
            &std::env::temp_dir().join("contract.json")
        ));
    }
}
