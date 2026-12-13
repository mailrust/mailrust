// SPDX-License-Identifier: AGPL-3.0-only
//! Every source file says its licence in its first lines: AGPL v3 for the mail client,
//! the mailrust Enterprise Edition License for Business. A file without one would leave
//! its licence to guesswork in the published code, so the tests do not let one in.

#[cfg(test)]
mod tests {
    use std::path::Path;

    const LICENCES: [&str; 2] = ["SPDX-License-Identifier: AGPL-3.0-only", "SPDX-License-Identifier: LicenseRef-mailrust-EE"];

    fn walk(dir: &Path, out: &mut Vec<std::path::PathBuf>) {
        for entry in std::fs::read_dir(dir).unwrap().flatten() {
            let path = entry.path();
            if path.is_dir() {
                walk(&path, out);
            } else if path.extension().and_then(|e| e.to_str()).is_some_and(|e| ["rs", "js", "css", "html"].contains(&e)) {
                out.push(path);
            }
        }
    }

    #[test]
    fn every_source_file_names_its_licence() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR"));
        let mut files = Vec::new();
        for dir in ["src", "templates", "static"] {
            walk(&root.join(dir), &mut files);
        }
        assert!(files.len() > 200, "the source tree was not found");
        let missing: Vec<String> = files
            .iter()
            .filter(|path| {
                let text = std::fs::read_to_string(path).unwrap_or_default();
                let head: String = text.lines().take(2).collect::<Vec<_>>().join("\n");
                !LICENCES.iter().any(|licence| head.contains(licence))
            })
            .map(|path| path.strip_prefix(root).unwrap().display().to_string())
            .collect();
        assert!(missing.is_empty(), "no SPDX line in the first two lines: {missing:?}");
    }
}
