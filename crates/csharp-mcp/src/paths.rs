//! 読み取り・書き込みのアクセス境界（仕様 4.1）。
//!
//! 1. ルートからの相対パスを結合し、`.` と `..` を字面で正規化してから境界内か確かめる。
//! 2. 存在する最寄りの祖先を実体パス（シンボリックリンク・ジャンクションを解決）にして、もう一度確かめる。
//!
//! macOS（APFS 既定）と Windows はパスの大文字小文字を区別しないため、比較も区別せずに行う。

use std::fmt;
use std::path::{Component, Path, PathBuf};

/// Unity プロジェクト内で、常に書き込みを拒否するディレクトリ（ルート直下）。
const ALWAYS_DENIED: &[&str] = &[
    "Library",
    "Temp",
    "Logs",
    "obj",
    "UserSettings",
    ".git",
    ".vs",
    ".idea",
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PathError {
    /// ルートの外。
    OutsideRoot(String),
    /// 読み取りはできるが書き込みは許可されていない。
    NotWritable(String),
    /// `--read-only` で起動している。
    ReadOnlyMode,
}

impl fmt::Display for PathError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            PathError::OutsideRoot(p) => write!(f, "path is outside the project root: {p}"),
            PathError::NotWritable(p) => write!(f, "path is not in a writable area: {p}"),
            PathError::ReadOnlyMode => write!(f, "server is running with --read-only"),
        }
    }
}

#[derive(Debug, Clone)]
pub struct PathGuard {
    root: PathBuf,
    write_roots: Vec<PathBuf>,
    read_only: bool,
    dotnet: bool,
}

impl PathGuard {
    /// `root` は存在するディレクトリであること。`write_roots` はルートからの相対パスまたは絶対パス。
    pub fn new(root: &Path, write_roots: &[PathBuf], read_only: bool) -> std::io::Result<Self> {
        let root = dunce::canonicalize(root)?;
        let write_roots = write_roots
            .iter()
            .map(|w| {
                let abs = normalize(&root.join(w));
                real_path(&abs).unwrap_or(abs)
            })
            .collect();
        Ok(Self {
            root,
            write_roots,
            read_only,
            dotnet: false,
        })
    }

    /// .NET の規則にする: 除外するフォルダ(bin、obj、node_modules、`.` で始まる名前)は、どの深さでも書き込めない。
    /// Unity のルート直下の規則(`ALWAYS_DENIED`)は使わない。
    pub fn dotnet(mut self) -> Self {
        self.dotnet = true;
        self
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// 読み取り用に解決する。ルート配下ならよい。
    pub fn resolve_read(&self, input: &str) -> Result<PathBuf, PathError> {
        let mut abs = normalize(&self.root.join(input));
        if !is_within(&abs, &self.root) {
            // 絶対パスがシンボリックリンク経由でルートを指していることがある
            // （macOS の /tmp → /private/tmp、Windows の subst ドライブやジャンクションなど）。
            // その場合は実体パスで判定し、以降は実体パスを使う。
            match real_path(&abs) {
                Some(real) if Path::new(input).is_absolute() && is_within(&real, &self.root) => {
                    abs = real
                }
                _ => return Err(PathError::OutsideRoot(input.to_string())),
            }
        }
        let real = real_path(&abs).unwrap_or_else(|| abs.clone());
        if !is_within(&real, &self.root) {
            return Err(PathError::OutsideRoot(input.to_string()));
        }
        Ok(abs)
    }

    /// 書き込み用に解決する。書き込み可能な領域の中で、常時拒否のディレクトリの外であること。
    pub fn resolve_write(&self, input: &str) -> Result<PathBuf, PathError> {
        if self.read_only {
            return Err(PathError::ReadOnlyMode);
        }
        let abs = self.resolve_read(input)?;
        let real = real_path(&abs).unwrap_or_else(|| abs.clone());
        for candidate in [&abs, &real] {
            let denied = if self.dotnet {
                // ファイル名を除いた、ルートからのフォルダの名前
                strip_prefix_ci(candidate, &self.root).is_some_and(|rel| {
                    rel.parent().is_some_and(|dirs| {
                        dirs.components().any(|c| {
                            crate::dotnet::is_excluded_dir(&c.as_os_str().to_string_lossy())
                        })
                    })
                })
            } else {
                ALWAYS_DENIED
                    .iter()
                    .any(|d| is_within(candidate, &self.root.join(d)))
            };
            let allowed = self.write_roots.iter().any(|w| is_within(candidate, w));
            if denied || !allowed {
                return Err(PathError::NotWritable(input.to_string()));
            }
        }
        Ok(abs)
    }

    /// 表示用のパス（ルートからの相対、区切りは `/`）。
    pub fn display(&self, path: &Path) -> String {
        let rel = strip_prefix_ci(path, &self.root).unwrap_or(path);
        let s: Vec<String> = rel
            .components()
            .map(|c| c.as_os_str().to_string_lossy().into_owned())
            .collect();
        s.join("/")
    }
}

/// `.` と `..` を字面で畳む（ファイルシステムには触れない）。
pub fn normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for c in path.components() {
        match c {
            Component::CurDir => {}
            Component::ParentDir => {
                if !out.pop() {
                    out.push("..");
                }
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// 存在する最寄りの祖先を実体パスにし、残りをつなげる。祖先が 1 つも存在しなければ None。
fn real_path(abs: &Path) -> Option<PathBuf> {
    let mut existing = abs;
    let mut rest = Vec::new();
    loop {
        if let Ok(real) = dunce::canonicalize(existing) {
            let mut p = real;
            for part in rest.iter().rev() {
                p.push(part);
            }
            return Some(p);
        }
        rest.push(existing.file_name()?.to_os_string());
        existing = existing.parent()?;
    }
}

/// 大文字小文字を区別しない OS かどうか。
const CASE_INSENSITIVE: bool = cfg!(any(windows, target_os = "macos"));

fn components_eq(a: &std::ffi::OsStr, b: &std::ffi::OsStr) -> bool {
    if CASE_INSENSITIVE {
        a.to_string_lossy().to_lowercase() == b.to_string_lossy().to_lowercase()
    } else {
        a == b
    }
}

fn strip_prefix_ci<'a>(path: &'a Path, base: &Path) -> Option<&'a Path> {
    let mut p = path.components();
    for b in base.components() {
        let a = p.next()?;
        if !components_eq(a.as_os_str(), b.as_os_str()) {
            return None;
        }
    }
    Some(p.as_path())
}

/// `path` が `base` と同じか、その配下か（コンポーネント単位で比べるので `Assets2` は `Assets` の配下ではない）。
pub fn is_within(path: &Path, base: &Path) -> bool {
    strip_prefix_ci(path, base).is_some()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn setup() -> (tempfile::TempDir, PathGuard) {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::create_dir_all(root.join("Assets/Scripts")).unwrap();
        fs::create_dir_all(root.join("Library/PackageCache")).unwrap();
        fs::create_dir_all(root.join("Packages/com.local.pkg")).unwrap();
        fs::write(root.join("Assets/Scripts/A.cs"), "class A {}").unwrap();
        let guard = PathGuard::new(root, &[PathBuf::from("Assets")], false).unwrap();
        (dir, guard)
    }

    #[cfg(unix)]
    #[test]
    fn absolute_path_through_symlinked_root_is_accepted() {
        let (d, _) = setup();
        let outer = tempfile::tempdir().unwrap();
        let link = outer.path().join("link");
        std::os::unix::fs::symlink(d.path(), &link).unwrap();
        let g = PathGuard::new(&link, &[PathBuf::from("Assets")], false).unwrap();
        let input = link.join("Assets/Scripts/A.cs");
        let resolved = g.resolve_read(input.to_str().unwrap()).unwrap();
        assert_eq!(g.display(&resolved), "Assets/Scripts/A.cs");
        assert!(g.resolve_write(input.to_str().unwrap()).is_ok());
        // リンクの外を指す絶対パスは拒否
        let other = outer.path().join("x.cs");
        assert!(g.resolve_read(other.to_str().unwrap()).is_err());
    }

    #[test]
    fn reads_inside_root_only() {
        let (_d, g) = setup();
        assert!(g.resolve_read("Assets/Scripts/A.cs").is_ok());
        assert!(g.resolve_read("Library/PackageCache").is_ok());
        assert!(matches!(
            g.resolve_read("../outside.cs"),
            Err(PathError::OutsideRoot(_))
        ));
        assert!(matches!(
            g.resolve_read("Assets/../../outside.cs"),
            Err(PathError::OutsideRoot(_))
        ));
    }

    #[test]
    fn dotnet_writes_anywhere_except_excluded_folders_at_any_depth() {
        let d = tempfile::tempdir().unwrap();
        fs::create_dir_all(d.path().join("src/App/obj")).unwrap();
        let g = PathGuard::new(d.path(), &[PathBuf::from(".")], false)
            .unwrap()
            .dotnet();
        assert!(g.resolve_write("src/App/Program.cs").is_ok());
        assert!(g.resolve_write("Library/Thing.cs").is_ok()); // Unity 用の名前は .NET では拒否しない
        for denied in [
            "src/App/obj/Gen.cs",
            "src/App/bin/Debug/X.cs",
            "obj/A.cs",
            "web/node_modules/x/A.cs",
            ".git/A.cs",
            "src/.hidden/A.cs",
        ] {
            assert!(
                matches!(g.resolve_write(denied), Err(PathError::NotWritable(_))),
                "{denied}"
            );
        }
        // Unity の規則はルート直下だけ
        let unity = PathGuard::new(d.path(), &[PathBuf::from(".")], false).unwrap();
        assert!(unity.resolve_write("src/App/obj/Gen.cs").is_ok());
        assert!(unity.resolve_write("obj/A.cs").is_err());
    }

    #[test]
    fn writes_only_inside_write_roots() {
        let (_d, g) = setup();
        assert!(g.resolve_write("Assets/Scripts/A.cs").is_ok());
        assert!(g.resolve_write("Assets/Scripts/New.cs").is_ok());
        assert!(matches!(
            g.resolve_write("Library/PackageCache/x.cs"),
            Err(PathError::NotWritable(_))
        ));
        assert!(matches!(
            g.resolve_write("Packages/com.local.pkg/x.cs"),
            Err(PathError::NotWritable(_))
        ));
        assert!(matches!(
            g.resolve_write("ProjectSettings/x.asset"),
            Err(PathError::NotWritable(_))
        ));
    }

    #[test]
    fn similar_prefix_is_not_inside() {
        let (d, g) = setup();
        fs::create_dir_all(d.path().join("Assets2")).unwrap();
        assert!(matches!(
            g.resolve_write("Assets2/x.cs"),
            Err(PathError::NotWritable(_))
        ));
    }

    #[test]
    fn read_only_mode_rejects_all_writes() {
        let (d, _) = setup();
        let g = PathGuard::new(d.path(), &[PathBuf::from("Assets")], true).unwrap();
        assert_eq!(
            g.resolve_write("Assets/Scripts/A.cs"),
            Err(PathError::ReadOnlyMode)
        );
    }

    #[test]
    fn display_is_relative_with_forward_slashes() {
        let (_d, g) = setup();
        let p = g.resolve_read("Assets/Scripts/A.cs").unwrap();
        assert_eq!(g.display(&p), "Assets/Scripts/A.cs");
    }

    #[cfg(unix)]
    #[test]
    fn symlink_escape_is_rejected() {
        let (d, g) = setup();
        let outside = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink(outside.path(), d.path().join("Assets/escape")).unwrap();
        assert!(matches!(
            g.resolve_read("Assets/escape/x.cs"),
            Err(PathError::OutsideRoot(_))
        ));
        assert!(g.resolve_write("Assets/escape/x.cs").is_err());
    }

    #[cfg(unix)]
    #[test]
    fn symlink_into_library_is_not_writable() {
        let (d, g) = setup();
        std::os::unix::fs::symlink(d.path().join("Library"), d.path().join("Assets/lib")).unwrap();
        assert!(matches!(
            g.resolve_write("Assets/lib/x.cs"),
            Err(PathError::NotWritable(_))
        ));
    }

    #[cfg(windows)]
    #[test]
    fn junction_or_symlink_escape_is_rejected_on_windows() {
        let (d, g) = setup();
        let outside = tempfile::tempdir().unwrap();
        // シンボリックリンクの作成には権限が要ることがあるので、作れなければこの検証は行わない。
        if std::os::windows::fs::symlink_dir(outside.path(), d.path().join("Assets/escape")).is_ok()
        {
            assert!(matches!(
                g.resolve_read("Assets/escape/x.cs"),
                Err(PathError::OutsideRoot(_))
            ));
        }
    }

    #[cfg(any(windows, target_os = "macos"))]
    #[test]
    fn comparison_ignores_case_on_case_insensitive_systems() {
        let (_d, g) = setup();
        assert!(g.resolve_write("assets/Scripts/A.cs").is_ok());
        assert!(matches!(
            g.resolve_write("library/x.cs"),
            Err(PathError::NotWritable(_))
        ));
    }
}
