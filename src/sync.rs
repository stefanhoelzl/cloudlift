//! The local side of the file sync: what goes up, and how results come back without ever
//! deleting a local file or overwriting one that the user edited.

use crate::git;
use anyhow::{Context, Result, bail};
use std::{
    collections::{BTreeMap, BTreeSet, HashSet},
    fs::{self, File, Metadata},
    io::{Read, Write},
    os::unix::fs::{MetadataExt, PermissionsExt, symlink},
    path::{Component, Path, PathBuf},
    process::Command,
};
use tempfile::{NamedTempFile, TempDir};

/// Recognizes that a file changed.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct Stamp {
    inode: u64,
    size: u64,
    modified: (i64, i64),
    changed: (i64, i64),
}

impl Stamp {
    fn of(m: &Metadata) -> Self {
        Stamp {
            inode: m.ino(),
            size: m.len(),
            modified: (m.mtime(), m.mtime_nsec()),
            changed: (m.ctime(), m.ctime_nsec()),
        }
    }
}

/// The local folder as it was when cloudlift started. All paths are relative to `root`.
pub struct Source {
    pub root: PathBuf,
    /// Where the command runs, below `root`.
    pub folder: PathBuf,
    pub is_repo: bool,
    files: BTreeMap<PathBuf, Stamp>,
    /// Gitignored files that were added with `--upload`.
    added: BTreeSet<PathBuf>,
    /// An empty git folder, to apply gitignore rules independently of the user's repo.
    rules: TempDir,
}

/// The repo's history in the form that the machine script expects.
pub struct History {
    pub archive: NamedTempFile,
}

#[derive(Default, Debug)]
pub struct Applied {
    pub written: usize,
    /// Files that the user edited, and where the job's version is.
    pub conflicts: Vec<(PathBuf, PathBuf)>,
    pub skipped: Vec<PathBuf>,
}

impl Source {
    /// Returns the folder's files, and the `--upload` patterns that match nothing.
    pub fn scan(workdir: &Path, upload: &[String]) -> Result<(Self, Vec<String>)> {
        let workdir = workdir
            .canonicalize()
            .with_context(|| format!("can't open the folder {}", workdir.display()))?;
        if !workdir.is_dir() {
            bail!("{} is not a folder", workdir.display());
        }
        let top = git::line(&workdir, &["rev-parse", "--show-toplevel"]).map(PathBuf::from);
        // A folder that the surrounding repo ignores isn't part of it.
        let top = top.filter(|top| {
            let mut c = git::command(top);
            *top == workdir
                || git::run(c.args(["check-ignore", "-q"]).arg(&workdir), b"", &[0]).is_err()
        });
        let (root, is_repo) = match top {
            Some(top) => (top, true),
            None => (workdir.clone(), false),
        };
        let folder = workdir.strip_prefix(&root).unwrap_or(Path::new("")).to_path_buf();

        let rules = empty_git_folder()?;
        if let Some(own) =
            git::line(&root, &["rev-parse", "--path-format=absolute", "--git-path", "info/exclude"])
                .filter(|_| is_repo)
            && Path::new(&own).exists()
        {
            fs::create_dir_all(rules.path().join("info"))?;
            fs::copy(own, rules.path().join("info/exclude"))?;
        }

        let mut source =
            Source { root, folder, is_repo, files: BTreeMap::new(), added: BTreeSet::new(), rules };
        for path in
            list_files(&source.root, rules_command(source.rules.path(), &source.root), is_repo)?
        {
            source.add(path);
        }
        let mut unmatched = Vec::new();
        for pattern in upload {
            let mut c = rules_command(source.rules.path(), &source.root);
            c.args(["ls-files", "-z", "--others", "--ignored", "-x", pattern]);
            let out = git::run(&mut c, b"", &[0])?;
            let mut matched = false;
            for path in git::paths(&out) {
                matched = true;
                for path in expand(&source.root, path)? {
                    if !source.files.contains_key(&path) && source.add(path.clone()) {
                        source.added.insert(path);
                    }
                }
            }
            if !matched {
                unmatched.push(pattern.clone());
            }
        }
        Ok((source, unmatched))
    }

    fn add(&mut self, path: PathBuf) -> bool {
        match fs::symlink_metadata(self.root.join(&path)) {
            Ok(m) if m.is_file() || m.is_symlink() => {
                self.files.insert(path, Stamp::of(&m));
                true
            }
            _ => false,
        }
    }

    /// Everything the machine needs to recreate the repo's history, except what it already knows.
    pub fn history(&self, known: &[String]) -> Result<History> {
        let root = &self.root;
        let refs = git::output(
            root,
            &[
                "for-each-ref",
                "--format=%(objectname) %(refname)",
                "refs/heads",
                "refs/tags",
                "refs/remotes",
            ],
        )?;
        let refs = String::from_utf8(refs).context("a branch name isn't valid UTF-8")?;
        let commit = git::line(root, &["rev-parse", "--verify", "-q", "HEAD"]);

        let dir = tempfile::tempdir()?;
        let mut wanted: BTreeSet<String> = commit.iter().cloned().collect();
        let mut updates = String::new();
        for (id, name) in refs.lines().filter_map(|l| l.split_once(' ')) {
            // Only points to another branch, for example refs/remotes/origin/HEAD.
            if name.starts_with("refs/remotes/") && name.ends_with("/HEAD") {
                continue;
            }
            wanted.insert(id.into());
            updates += &format!("create {name} {id}\n");
        }
        let mut revisions: String = wanted.iter().map(|w| format!("{w}\n")).collect();
        revisions.extend(known.iter().map(|k| format!("^{k}\n")));
        let mut c = git::command(root);
        c.args(["pack-objects", "-q", "--revs", "--thin", "--delta-base-offset", "--stdout"]);
        // Straight into a file, because the history can be large.
        let pack = File::create(dir.path().join("pack"))?;
        let mut child = c
            .stdin(std::process::Stdio::piped())
            .stdout(pack)
            .stderr(std::process::Stdio::null())
            .spawn()?;
        child.stdin.take().context("no stdin")?.write_all(revisions.as_bytes())?;
        if !child.wait()?.success() {
            bail!("couldn't pack the repo's history");
        }
        fs::write(dir.path().join("refs"), updates)?;

        let head = match git::line(root, &["symbolic-ref", "-q", "HEAD"]) {
            Some(branch) => format!("ref: {branch}\n"),
            None => format!("{}\n", commit.clone().context("the repo has no current commit")?),
        };
        fs::write(dir.path().join("HEAD"), head)?;
        fs::write(dir.path().join("has-commit"), if commit.is_some() { "1" } else { "" })?;

        let config = dir.path().join("config");
        fs::write(&config, "")?;
        let mut c = git::command(root);
        c.args([
            "config",
            "--local",
            "-z",
            "--get-regexp",
            r"^(branch\..*\.(remote|merge)|remote\..*\.(url|fetch))$",
        ]);
        for entry in git::run(&mut c, b"", &[0, 1])?.split(|b| *b == 0) {
            let entry = String::from_utf8_lossy(entry);
            if let Some((key, value)) = entry.split_once('\n') {
                let mut c = Command::new("git");
                c.args(["config", "--file"]).arg(&config).args([
                    "--add",
                    key,
                    &git::public_url(value),
                ]);
                git::run(&mut c, b"", &[0])?;
            }
        }
        // Without this, git on the machine would look for commits that a shallow clone lacks.
        if known.is_empty()
            && let Some(shallow) =
                git::line(root, &["rev-parse", "--path-format=absolute", "--git-path", "shallow"])
            && Path::new(&shallow).exists()
        {
            fs::copy(shallow, dir.path().join("shallow"))?;
        }

        let names: Vec<PathBuf> = fs::read_dir(dir.path())?
            .map(|e| Ok(PathBuf::from(e?.file_name())))
            .collect::<Result<_>>()?;
        Ok(History { archive: archive(dir.path(), names.iter())? })
    }

    /// Commits that the remote probably knows, newest first.
    pub fn candidates(&self) -> Result<String> {
        let mut c = git::command(&self.root);
        c.args(["rev-list", "--max-count=2000", "--all", "--remotes"]);
        Ok(String::from_utf8(git::run(&mut c, b"", &[0])?)?)
    }

    /// The files that differ from the last commit, and the files that were deleted since.
    pub fn changes(&self) -> Result<(Vec<PathBuf>, Vec<PathBuf>)> {
        if !self.is_repo
            || git::line(&self.root, &["rev-parse", "--verify", "-q", "HEAD"]).is_none()
        {
            return Ok((self.files.keys().cloned().collect(), Vec::new()));
        }
        let list = |args: &[&str]| -> Result<HashSet<PathBuf>> {
            Ok(git::paths(&git::output(&self.root, args)?).collect())
        };
        let committed = list(&["ls-tree", "-r", "-z", "--name-only", "--full-tree", "HEAD"])?;
        let different =
            list(&["diff", "--name-only", "-z", "--no-renames", "--no-ext-diff", "HEAD"])?;
        // Filters such as Git LFS: the commit contains something else than the file.
        let mut c = git::command(&self.root);
        c.args(["check-attr", "-z", "--stdin", "filter"]);
        let input = git::join_nul(committed.iter().map(PathBuf::as_path));
        let attributes = git::run(&mut c, &input, &[0])?;
        let fields: Vec<PathBuf> = git::paths(&attributes).collect();
        let filtered: HashSet<&PathBuf> = fields
            .chunks(3)
            .filter(|f| {
                f.len() == 3 && f[2] != Path::new("unspecified") && f[2] != Path::new("unset")
            })
            .map(|f| &f[0])
            .collect();
        let upload = self
            .files
            .keys()
            .filter(|p| !committed.contains(*p) || different.contains(*p) || filtered.contains(p));
        let deleted = different
            .iter()
            .filter(|p| committed.contains(*p) && fs::symlink_metadata(self.root.join(p)).is_err());
        Ok((upload.cloned().collect(), deleted.cloned().collect()))
    }

    pub fn archive(&self, files: &[PathBuf]) -> Result<NamedTempFile> {
        archive(&self.root, files.iter())
    }

    /// Picks the results to fetch from the files that changed on the machine. Also returns the
    /// `--download` patterns that match nothing.
    pub fn results(
        &self,
        changed: Vec<PathBuf>,
        download: &[String],
    ) -> Result<(Vec<PathBuf>, Vec<String>)> {
        let changed: Vec<PathBuf> = changed.into_iter().filter(|p| is_safe(p)).collect();
        let mut wanted = BTreeSet::new();
        let mut new = Vec::new();
        for path in &changed {
            if self.files.contains_key(path) && !self.added.contains(path) {
                wanted.insert(path.clone());
            } else if has_symlink_above(&self.root, path) {
                // git refuses such paths. They can't be written anyway; `apply` reports them.
                wanted.insert(path.clone());
            } else {
                new.push(path.as_path());
            }
        }
        let mut c = rules_command(self.rules.path(), &self.root);
        c.args(["check-ignore", "-z", "--stdin", "--no-index"]);
        let ignored = git::run(&mut c, &git::join_nul(new.iter().copied()), &[0, 1])?;
        let ignored: HashSet<PathBuf> = git::paths(&ignored).collect();
        wanted.extend(new.iter().filter(|p| !ignored.contains(**p)).map(|p| p.to_path_buf()));

        let mut unmatched = Vec::new();
        let (git_folder, nothing) = (empty_git_folder()?, tempfile::tempdir()?);
        let all = git::join_nul(changed.iter().map(PathBuf::as_path));
        for pattern in download {
            let mut file = NamedTempFile::new()?;
            writeln!(file, "{pattern}")?;
            let mut c = git::command(nothing.path());
            c.arg(format!("--git-dir={}", git_folder.path().display()))
                .arg(format!("--work-tree={}", nothing.path().display()))
                .arg("-c")
                .arg(format!("core.excludesFile={}", file.path().display()))
                .args(["check-ignore", "-z", "--stdin", "--no-index"]);
            let matched: Vec<PathBuf> = git::paths(&git::run(&mut c, &all, &[0, 1])?).collect();
            if matched.is_empty() {
                unmatched.push(pattern.clone());
            }
            wanted.extend(matched);
        }
        Ok((wanted.into_iter().collect(), unmatched))
    }

    /// Writes the results into the local folder.
    pub fn apply(&self, results: File) -> Result<Applied> {
        let mut applied = Applied::default();
        let mut archive = tar::Archive::new(zstd::Decoder::new(results)?);
        for entry in archive.entries()? {
            let mut entry = entry?;
            let path = entry.path()?.into_owned();
            let kind = entry.header().entry_type();
            if !is_safe(&path) || !(kind.is_file() || kind.is_symlink()) {
                continue;
            }
            if has_symlink_above(&self.root, &path) {
                applied.skipped.push(path);
                continue;
            }
            let target = self.root.join(&path);
            let parent = target.parent().context("no parent folder")?;
            if fs::create_dir_all(parent).is_err() {
                // A local file is where the job has a folder.
                applied.skipped.push(path);
                continue;
            }
            // Written completely before it gets its name, so that no half file can appear.
            let new = tempfile::Builder::new().prefix(".cloudlift-").tempdir_in(parent)?;
            let new_file = new.path().join("new");
            if kind.is_symlink() {
                symlink(entry.link_name()?.context("link without target")?, &new_file)?;
            } else {
                // Created by name, so that the user's default permissions apply.
                std::io::copy(&mut entry, &mut File::create(&new_file)?)?;
                let mode = fs::metadata(&new_file)?.permissions().mode();
                if entry.header().mode()? & 0o100 != 0 {
                    let executable = mode | ((mode & 0o444) >> 2);
                    fs::set_permissions(&new_file, fs::Permissions::from_mode(executable))?;
                }
            }
            let current = fs::symlink_metadata(&target).ok();
            if let Some(m) = &current
                && same(&target, m, &new_file)?
            {
                continue;
            }
            let untouched = current.as_ref().map(Stamp::of) == self.files.get(&path).copied();
            if untouched {
                if let Some(m) = current.filter(|m| m.is_file() && !kind.is_symlink()) {
                    // Keep the local permissions, except for the executable bit.
                    let mut mode = m.permissions().mode() & 0o7666;
                    if entry.header().mode()? & 0o100 != 0 {
                        mode |= (mode & 0o444) >> 2;
                    }
                    fs::set_permissions(&new_file, fs::Permissions::from_mode(mode))?;
                }
                fs::rename(&new_file, &target)?;
                applied.written += 1;
            } else {
                let beside = free_name(&path, &self.root);
                fs::rename(&new_file, self.root.join(&beside))?;
                applied.conflicts.push((path, beside));
            }
        }
        Ok(applied)
    }
}

fn empty_git_folder() -> Result<TempDir> {
    let dir = tempfile::tempdir()?;
    let mut c = git::command(dir.path());
    git::run(c.args(["init", "-q", "--bare", "--template=", "."]), b"", &[0])?;
    Ok(dir)
}

/// git with the user's ignore rules for `root`, but without the repo that may be there.
fn rules_command(rules: &Path, root: &Path) -> Command {
    let mut c = git::command(root);
    c.arg(format!("--git-dir={}", rules.display())).arg(format!("--work-tree={}", root.display()));
    c
}

/// All files in a folder that aren't gitignored, also in repos and submodules inside it.
fn list_files(dir: &Path, mut rules: Command, is_repo: bool) -> Result<BTreeSet<PathBuf>> {
    let out = if is_repo {
        git::output(dir, &["ls-files", "-z", "--cached", "--others", "--exclude-standard"])?
    } else {
        git::run(rules.args(["ls-files", "-z", "--others", "--exclude-standard"]), b"", &[0])?
    };
    let mut files = BTreeSet::new();
    for path in git::paths(&out) {
        let full = dir.join(&path);
        if fs::symlink_metadata(&full).is_ok_and(|m| m.is_dir()) {
            let empty = empty_git_folder()?;
            let inner =
                list_files(&full, rules_command(empty.path(), &full), full.join(".git").exists())?;
            files.extend(inner.into_iter().map(|p| path.join(p)));
        } else {
            files.insert(path);
        }
    }
    Ok(files)
}

/// git names a folder that is a repo of its own as a whole.
fn expand(root: &Path, path: PathBuf) -> Result<Vec<PathBuf>> {
    if !fs::symlink_metadata(root.join(&path)).is_ok_and(|m| m.is_dir()) {
        return Ok(vec![path]);
    }
    let mut files = Vec::new();
    for entry in fs::read_dir(root.join(&path))? {
        let name = entry?.file_name();
        if name != ".git" {
            files.extend(expand(root, path.join(name))?);
        }
    }
    Ok(files)
}

/// A compressed archive of these files. Files that disappear meanwhile are left out.
fn archive<'a>(root: &Path, files: impl Iterator<Item = &'a PathBuf>) -> Result<NamedTempFile> {
    let out = NamedTempFile::new()?;
    let mut tar = tar::Builder::new(zstd::Encoder::new(out.reopen()?, 3)?);
    for path in files {
        let full = root.join(path);
        let Ok(m) = fs::symlink_metadata(&full) else { continue };
        let mut header = tar::Header::new_gnu();
        header.set_mtime(m.mtime().max(0) as u64);
        header.set_uid(0);
        header.set_gid(0);
        if m.is_symlink() {
            header.set_entry_type(tar::EntryType::Symlink);
            header.set_mode(0o777);
            header.set_size(0);
            tar.append_link(&mut header, path, fs::read_link(&full)?)?;
        } else if m.is_file() {
            let file = match File::open(&full) {
                Ok(f) => f,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                Err(e) => return Err(e).with_context(|| format!("can't read {}", full.display())),
            };
            header.set_entry_type(tar::EntryType::Regular);
            header.set_mode(m.permissions().mode() & 0o777);
            header.set_size(m.len());
            // A file that shrinks or grows meanwhile must not damage the archive.
            let content = file.chain(std::io::repeat(0)).take(m.len());
            tar.append_data(&mut header, path, content)?;
        }
    }
    tar.into_inner()?.finish()?;
    Ok(out)
}

/// The machine is not trusted to name files outside the folder, or inside a git repo.
fn is_safe(path: &Path) -> bool {
    path.components().next().is_some()
        && path.components().all(|c| match c {
            Component::Normal(name) => !name.eq_ignore_ascii_case(".git"),
            _ => false,
        })
}

fn has_symlink_above(root: &Path, path: &Path) -> bool {
    let above = path.ancestors().skip(1).filter(|a| !a.as_os_str().is_empty());
    above.into_iter().any(|a| fs::symlink_metadata(root.join(a)).is_ok_and(|m| m.is_symlink()))
}

fn same(a: &Path, a_meta: &Metadata, b: &Path) -> Result<bool> {
    let b_meta = fs::symlink_metadata(b)?;
    if a_meta.is_symlink() && b_meta.is_symlink() {
        return Ok(fs::read_link(a)? == fs::read_link(b)?);
    }
    let executable = |m: &Metadata| m.permissions().mode() & 0o100;
    if !a_meta.is_file()
        || !b_meta.is_file()
        || a_meta.len() != b_meta.len()
        || executable(a_meta) != executable(&b_meta)
    {
        return Ok(false);
    }
    let (Ok(mut a), mut b) = (File::open(a), File::open(b)?) else { return Ok(false) };
    let (mut x, mut y) = (vec![0; 1 << 16], vec![0; 1 << 16]);
    loop {
        let n = a.read(&mut x)?;
        if n == 0 {
            return Ok(true);
        }
        if b.read_exact(&mut y[..n]).is_err() || x[..n] != y[..n] {
            return Ok(false);
        }
    }
}

/// `file.cloudlift`, or `file.cloudlift.2` and so on if that exists.
fn free_name(path: &Path, root: &Path) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(".cloudlift");
    let mut free = PathBuf::from(&name);
    let mut n = 1;
    while fs::symlink_metadata(root.join(&free)).is_ok() {
        n += 1;
        let mut next = name.clone();
        next.push(format!(".{n}"));
        free = next.into();
    }
    free
}

#[cfg(test)]
mod tests {
    use super::*;

    fn folder(files: &[(&str, &str)]) -> TempDir {
        let dir = tempfile::tempdir().unwrap();
        for (path, content) in files {
            let path = dir.path().join(path);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, content).unwrap();
        }
        dir
    }

    fn names(source: &Source) -> Vec<&str> {
        source.files.keys().map(|p| p.to_str().unwrap()).collect()
    }

    fn strings(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| s.to_string()).collect()
    }

    fn results(changed: &[(&str, &str)]) -> File {
        let dir = folder(changed);
        let paths: Vec<PathBuf> = changed.iter().map(|(p, _)| p.into()).collect();
        archive(dir.path(), paths.iter()).unwrap().reopen().unwrap()
    }

    #[test]
    fn ignored_files_stay_unless_a_pattern_names_them() {
        let dir = folder(&[
            (".gitignore", "*.log\nout/\n"),
            ("a b.txt", ""),
            ("x.log", ""),
            ("out/1", ""),
            ("out/2", ""),
        ]);
        let (s, unmatched) = Source::scan(dir.path(), &strings(&["out/1", "nothing"])).unwrap();
        assert_eq!(names(&s), [".gitignore", "a b.txt", "out/1"]);
        assert_eq!(unmatched, ["nothing"]);
        assert!(!s.is_repo);
    }

    #[test]
    fn ignored_results_stay_unless_a_pattern_names_them() {
        let dir = folder(&[(".gitignore", "*.log\nout/\n"), ("out/up", "")]);
        let (s, _) = Source::scan(dir.path(), &strings(&["out/up"])).unwrap();
        let changed = [
            ".gitignore",
            "new",
            "out/up",
            "out/bin/app",
            "x.log",
            "../evil",
            "/evil",
            "a/.git/config",
        ];
        let changed: Vec<PathBuf> = changed.iter().map(PathBuf::from).collect();
        let (wanted, _) = s.results(changed.clone(), &[]).unwrap();
        assert_eq!(wanted, [".gitignore", "new"].map(PathBuf::from));
        let (wanted, unmatched) = s.results(changed, &strings(&["out/bin/", "nope"])).unwrap();
        assert_eq!(wanted, [".gitignore", "new", "out/bin/app"].map(PathBuf::from));
        assert_eq!(unmatched, ["nope"]);
    }

    #[test]
    fn edited_and_new_local_files_are_never_overwritten() {
        let dir =
            folder(&[("edited", "old"), ("same", "old"), ("untouched", "old"), ("deleted", "old")]);
        let (s, _) = Source::scan(dir.path(), &[]).unwrap();
        let path = |p: &str| dir.path().join(p);
        fs::write(path("edited"), "mine").unwrap();
        fs::write(path("same"), "job").unwrap();
        fs::write(path("created"), "mine").unwrap();
        fs::remove_file(path("deleted")).unwrap();
        let all =
            ["edited", "same", "untouched", "deleted", "created", "new/file"].map(|p| (p, "job"));
        let applied = s.apply(results(&all)).unwrap();
        let read = |p: &str| fs::read_to_string(path(p)).unwrap_or_default();
        assert_eq!((read("edited"), read("edited.cloudlift")), ("mine".into(), "job".into()));
        assert_eq!((read("created"), read("created.cloudlift")), ("mine".into(), "job".into()));
        assert_eq!((read("deleted"), read("deleted.cloudlift")), ("".into(), "job".into()));
        assert_eq!(
            (read("same"), read("untouched"), read("new/file")),
            ("job".into(), "job".into(), "job".into())
        );
        assert_eq!((applied.written, applied.conflicts.len()), (2, 3));
        assert!(!path("same.cloudlift").exists());
        // A second conflict doesn't overwrite the first one.
        s.apply(results(&[("edited", "job 2")])).unwrap();
        assert_eq!(
            (read("edited.cloudlift"), read("edited.cloudlift.2")),
            ("job".into(), "job 2".into())
        );
    }

    #[test]
    fn results_are_never_written_through_a_link() {
        let outside = folder(&[("file", "precious")]);
        let dir = folder(&[("a", "")]);
        symlink(outside.path(), dir.path().join("link")).unwrap();
        let (s, _) = Source::scan(dir.path(), &[]).unwrap();
        let applied = s.apply(results(&[("link/file", "evil")])).unwrap();
        assert_eq!(applied.skipped, [PathBuf::from("link/file")]);
        assert_eq!(fs::read_to_string(outside.path().join("file")).unwrap(), "precious");
    }

    #[test]
    fn the_executable_bit_comes_back_and_other_permissions_stay() {
        let dir = folder(&[("script", "old")]);
        fs::set_permissions(dir.path().join("script"), fs::Permissions::from_mode(0o600)).unwrap();
        let (s, _) = Source::scan(dir.path(), &[]).unwrap();
        let job = folder(&[("script", "new")]);
        fs::set_permissions(job.path().join("script"), fs::Permissions::from_mode(0o777)).unwrap();
        s.apply(archive(job.path(), [PathBuf::from("script")].iter()).unwrap().reopen().unwrap())
            .unwrap();
        let mode = fs::metadata(dir.path().join("script")).unwrap().permissions().mode();
        assert_eq!(mode & 0o600, 0o600);
        assert_eq!(mode & 0o066, 0);
        assert_ne!(mode & 0o100, 0);
    }
}
