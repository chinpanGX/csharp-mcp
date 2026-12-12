//! コマンドライン引数（仕様 2.1）。依存を増やさないよう手書きで解析する。

use std::path::PathBuf;

pub const USAGE: &str = "\
csharp-mcp: MCP server for searching and editing C# code in Unity projects (stdio)

USAGE:
    csharp-mcp [OPTIONS]

OPTIONS:
    --root <DIR>          Project root (default: current directory)
    --solution <PATH>     .csproj, .sln, .slnx or .slnf to load (relative to root). Unity projects
                          use it for preprocessor symbols only
    --read-only           Reject every write
    --allow-write <DIR>   Also allow writes under DIR (repeatable; default writable area is Assets/
                          in Unity projects and the whole root in .NET projects)
    --no-semantic         Do not start the C# worker (syntax layer only). In .NET projects the
                          worker runs the repository's MSBuild code to load the projects
    --worker <PATH>       C# worker for semantic tools (default: $CSHARP_MCP_WORKER, then
                          csharp-mcp-worker next to this executable)
    -h, --help            Print this help
    -V, --version         Print version
";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Options {
    pub root: PathBuf,
    pub solution: Option<PathBuf>,
    pub read_only: bool,
    pub allow_write: Vec<PathBuf>,
    pub worker: Option<PathBuf>,
    pub no_semantic: bool,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Command {
    Run(Options),
    Help,
    Version,
}

impl Options {
    /// 書き込みを許可する領域（ルートからの相対）。既定は Unity なら `Assets/`、.NET ならルート全体。
    pub fn write_roots(&self, unity: bool) -> Vec<PathBuf> {
        let mut v = vec![PathBuf::from(if unity { "Assets" } else { "." })];
        v.extend(self.allow_write.iter().cloned());
        v
    }
}

pub fn parse<I: IntoIterator<Item = String>>(args: I) -> Result<Command, String> {
    let mut opts = Options {
        root: PathBuf::from("."),
        solution: None,
        read_only: false,
        allow_write: Vec::new(),
        worker: None,
        no_semantic: false,
    };
    let mut it = args.into_iter();
    while let Some(arg) = it.next() {
        // `--key=value` も受け付ける。
        let (key, inline) = match arg.split_once('=') {
            Some((k, v)) if k.starts_with("--") => (k.to_string(), Some(v.to_string())),
            _ => (arg.clone(), None),
        };
        let mut value = |name: &str| -> Result<String, String> {
            inline
                .clone()
                .or_else(|| it.next())
                .filter(|v| !v.is_empty())
                .ok_or_else(|| format!("{name} needs a value"))
        };
        match key.as_str() {
            "-h" | "--help" => return Ok(Command::Help),
            "-V" | "--version" => return Ok(Command::Version),
            "--root" => opts.root = PathBuf::from(value("--root")?),
            "--solution" => opts.solution = Some(PathBuf::from(value("--solution")?)),
            "--allow-write" => opts
                .allow_write
                .push(PathBuf::from(value("--allow-write")?)),
            "--worker" => opts.worker = Some(PathBuf::from(value("--worker")?)),
            "--read-only" if inline.is_none() => opts.read_only = true,
            "--no-semantic" if inline.is_none() => opts.no_semantic = true,
            other => return Err(format!("unknown argument: {other}\n\n{USAGE}")),
        }
    }
    Ok(Command::Run(opts))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(s: &[&str]) -> Vec<String> {
        s.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn defaults() {
        let Command::Run(o) = parse(args(&[])).unwrap() else {
            panic!()
        };
        assert_eq!(o.root, PathBuf::from("."));
        assert!(!o.read_only);
        assert_eq!(o.write_roots(true), vec![PathBuf::from("Assets")]);
        assert_eq!(o.write_roots(false), vec![PathBuf::from(".")]);
        assert!(!o.no_semantic);
    }

    #[test]
    fn no_semantic_flag() {
        let Command::Run(o) = parse(args(&["--no-semantic"])).unwrap() else {
            panic!()
        };
        assert!(o.no_semantic);
        assert!(parse(args(&["--no-semantic=1"])).is_err());
    }

    #[test]
    fn all_options() {
        let Command::Run(o) = parse(args(&[
            "--root",
            "/p",
            "--solution=Game.sln",
            "--read-only",
            "--allow-write",
            "Packages/com.example",
            "--allow-write=Tools",
            "--worker",
            "/w/csharp-mcp-worker",
        ]))
        .unwrap() else {
            panic!()
        };
        assert_eq!(o.root, PathBuf::from("/p"));
        assert_eq!(o.solution, Some(PathBuf::from("Game.sln")));
        assert!(o.read_only);
        assert_eq!(o.write_roots(true).len(), 3);
        assert_eq!(o.worker, Some(PathBuf::from("/w/csharp-mcp-worker")));
    }

    #[test]
    fn worker_is_unset_by_default() {
        let Command::Run(o) = parse(args(&[])).unwrap() else {
            panic!()
        };
        assert_eq!(o.worker, None);
        assert!(parse(args(&["--worker"])).is_err());
    }

    #[test]
    fn errors_and_flags() {
        assert!(parse(args(&["--root"])).is_err());
        assert!(parse(args(&["--bogus"])).is_err());
        assert!(parse(args(&["--read-only=false"])).is_err());
        assert_eq!(parse(args(&["--help"])).unwrap(), Command::Help);
        assert_eq!(parse(args(&["-V"])).unwrap(), Command::Version);
    }
}
