// Where a command ran and where it may write, as TermAl can tell without the
// runtime's help (Engram w-108a13d58018 criterion 2, tm-winf step 2). Owns
// path keys and resolution, worktree roots and their short-lived cache, the
// tracking of a shell that keeps a `cd` between commands, network-path
// guards, and the judgement of which worktree a recognised check tested.
// Does not own command recognition (`recognition.rs`), overlap
// marking and the recorder hooks (`engram/turn_checks/lifecycle.rs`), or the toolchain
// label (`toolchain.rs`). Split out of `engram/turn_checks/lifecycle.rs`.

use crate::engram::check::recognition::{
    EngramCheckCommand, EngramCommandExit, EngramShellDialect, engram_check_line,
    engram_focused_launch_env_prefix_len, engram_is_absolute_launcher_script,
    engram_is_launch_only_focused_command, engram_program_name, engram_shell_word_spans_as,
    engram_shell_words_as,
};
use crate::engram::source::{EngramBasisPlace, EngramWorkSourceRoot};
use crate::engram::turn_checks::{EngramHost, EngramLostMove, engram_command_position};
use crate::host_reads::bounded_file_read::read_bounded_file_versioned;
use crate::mailbox_test_request::mailbox_test_message_selector_valid;
use crate::session::RuntimeToken;
use crate::state::SessionRecord;
use crate::turns::LOCAL_REMOTE_ID;
use crate::wire::{Agent, Project};
use crate::workspace_watch::workspace_path_is_link_or_reparse;
use std::collections::{HashMap, VecDeque};
use std::ffi::OsString;
use std::fs;
use std::path::{Component, Path as FsPath, PathBuf, Prefix};
use std::sync::Mutex;
use std::time::Duration;

/// `path` as paths of one file system compare in: forward slashes, no
/// Windows verbatim prefix, no trailing separator, and case-folded where the
/// platform's usual file system ignores case (Windows and macOS), which errs
/// towards two paths being the same. That suits overlap, where treating two
/// places as one only makes a check unknown, and the change hint of a turn
/// measured in a named root, where it can only count a change, never miss
/// one; what a check is credited to is judged on `engram_exact_path_key`
/// instead.
pub(crate) fn engram_path_key(path: &FsPath) -> String {
    let text = engram_exact_path_key(path);
    if cfg!(any(windows, target_os = "macos")) {
        text.to_lowercase()
    } else {
        text
    }
}

/// `engram_path_key` without the case folding: on a case-sensitive volume
/// (which macOS and Windows allow) two worktrees may differ only in case,
/// and crediting one with the other's test would be wrong. Resolved paths
/// carry the case the file system stores, so the same place compares equal.
pub(crate) fn engram_exact_path_key(path: &FsPath) -> String {
    let text = path.to_string_lossy().replace('\\', "/");
    let text = match text.strip_prefix("//?/UNC/") {
        Some(share) => format!("//{share}"),
        None => text.strip_prefix("//?/").unwrap_or(&text).to_owned(),
    };
    let trimmed = text.trim_end_matches('/');
    if trimmed.is_empty() {
        "/".to_owned()
    } else {
        trimmed.to_owned()
    }
}

/// The key (`engram_path_key`) of `path` with every link on its existing part
/// resolved (`engram_canonical_path`).
pub(crate) fn engram_canonical_path_key(path: &FsPath) -> String {
    engram_path_key(&engram_canonical_path(path))
}

/// `path` with every link on its existing part resolved: the longest leading
/// part that exists is resolved, and the rest, which cannot hold a link, is
/// appended with its `.` and `..` steps resolved by name. So a test selector
/// or a glob under a link (`linked/test_x.py::test`, `linked/test_*.py`)
/// resolves through the link, and a directory spelled through an alias
/// (`/var` for `/private/var`, a Windows short name) is its resolved form.
pub(crate) fn engram_canonical_path(path: &FsPath) -> PathBuf {
    let components = path.components().collect::<Vec<_>>();
    let append = |mut resolved: PathBuf, rest: &[std::path::Component]| {
        for component in rest {
            match component {
                std::path::Component::ParentDir => {
                    resolved.pop();
                }
                std::path::Component::CurDir => {}
                other => resolved.push(other),
            }
        }
        resolved
    };
    (1..=components.len())
        .rev()
        .find_map(|existing| {
            let prefix = components[..existing].iter().collect::<PathBuf>();
            std::fs::canonicalize(prefix)
                .ok()
                .map(|resolved| append(resolved, &components[existing..]))
        })
        .unwrap_or_else(|| append(PathBuf::new(), &components))
}

/// Whether the path with key `path` is `root` or lies beneath it.
pub(crate) fn engram_path_within(path: &str, root: &str) -> bool {
    path.strip_prefix(root)
        .is_some_and(|rest| rest.is_empty() || rest.starts_with('/') || root.ends_with('/'))
}

/// The worktree `workdir` lies in: the nearest ancestor of its resolved path
/// holding a `.git` entry, itself resolved, or the resolved path outside a
/// worktree. Sessions in one worktree share its content whichever
/// subdirectory each works in, however their paths are spelled, and even
/// when a workdir does not exist (yet): the root is resolved on its own.
pub(crate) fn engram_worktree_root_path(workdir: &FsPath) -> PathBuf {
    let path = std::fs::canonicalize(workdir).unwrap_or_else(|_| workdir.to_path_buf());
    let root = path
        .ancestors()
        .find(|ancestor| ancestor.join(".git").exists())
        .unwrap_or(&path);
    std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf())
}

/// How long a worktree key is remembered, and how many are.
const ENGRAM_WORKTREE_KEY_TTL: Duration = Duration::from_secs(30);
const ENGRAM_WORKTREE_KEY_CACHE_LIMIT: usize = 256;

/// Worktree keys (`engram_worktree_root`) by workdir, with when each was
/// resolved.
pub(crate) fn engram_worktree_keys()
-> &'static Mutex<HashMap<PathBuf, (String, std::time::Instant)>> {
    static KEYS: std::sync::OnceLock<Mutex<HashMap<PathBuf, (String, std::time::Instant)>>> =
        std::sync::OnceLock::new();
    KEYS.get_or_init(Default::default)
}

/// The key (`engram_path_key`) of the worktree `workdir` lies in
/// (`engram_worktree_root_path`), resolved on the file system, so never under
/// the state lock, and remembered for a short while so a busy session does
/// not walk the file system for every command. Nothing depends on this cache
/// keeping a key: a session's own key is kept on its record
/// (`workdir_worktree`), refreshed whenever it reports a command or an edit.
/// A worktree created or removed around a workdir is seen once the remembered
/// key expires. A network path
/// (`engram_network_path`) is keyed as written, unresolved: resolving it can
/// block for a network timeout on the runtime's event reader, and no check
/// runs there (`engram_check_worktree` takes such a path to lead out).
pub(crate) fn engram_worktree_root(workdir: &FsPath) -> String {
    let keys = engram_worktree_keys();
    let now = std::time::Instant::now();
    if let Some((key, remembered_at)) = keys
        .lock()
        .expect("Engram worktree key cache mutex poisoned")
        .get(workdir)
        && now.duration_since(*remembered_at) < ENGRAM_WORKTREE_KEY_TTL
    {
        return key.clone();
    }
    let key = if engram_network_path(&workdir.to_string_lossy()) {
        engram_path_key(workdir)
    } else {
        engram_path_key(&engram_worktree_root_path(workdir))
    };
    let mut keys = keys
        .lock()
        .expect("Engram worktree key cache mutex poisoned");
    if keys.len() >= ENGRAM_WORKTREE_KEY_CACHE_LIMIT {
        keys.retain(|_, (_, remembered_at)| {
            now.duration_since(*remembered_at) < ENGRAM_WORKTREE_KEY_TTL
        });
        if keys.len() >= ENGRAM_WORKTREE_KEY_CACHE_LIMIT {
            keys.clear();
        }
    }
    keys.insert(workdir.to_path_buf(), (key.clone(), now));
    key
}

/// At most this many places a lost shell is kept among
/// (`EngramShellDirectory::lost_among`); past it, the shell may be anywhere.
pub(crate) const ENGRAM_LOST_PLACES_LIMIT: usize = 32;

/// Where the shell of one runtime is presumed to be, if it keeps a `cd`
/// between commands (`engram_shell_move`). A runtime other than `runtime`
/// starts its shell afresh in the workdir.
#[derive(Clone, Debug)]
pub(crate) struct EngramShellDirectory {
    pub(crate) runtime: Option<RuntimeToken>,
    /// The presumed directory, or `None` once a command moved the shell
    /// where TermAl cannot follow.
    pub(crate) directory: Option<String>,
    /// A move a running command makes, by its key: where its `cd` leads, or
    /// `None` when that cannot be resolved. It settles when the command ends
    /// (`engram_settle_shell_move`): a denied command never ran, and one
    /// that failed may have stopped before or after its `cd`. At most one is
    /// pending; a second loses the shell.
    pub(crate) pending: Option<(String, Option<String>)>,
    /// While TermAl cannot follow the shell (`directory` is `None`), every
    /// place it may be in: where it was when TermAl lost it, where a move
    /// then pending led, and each absolute literal target of the directory
    /// changes since, resolved (`engram_resolve_lost_move`). Empty while the
    /// shell is followed; at most `ENGRAM_LOST_PLACES_LIMIT`. It bounds where
    /// a command of the lost shell may write (`engram_command_write_places`),
    /// never where a test is credited.
    pub(crate) lost_among: Vec<String>,
    /// Whether a change since TermAl lost the shell named a target it cannot
    /// place exactly (`engram_line_changes`, `engram_resolve_lost_move`:
    /// `cd $X`, `popd`, a relative target, a loop), or the places grew past
    /// their limit, so the shell may be anywhere.
    pub(crate) lost_unbounded: bool,
}

impl EngramShellDirectory {
    /// A shell of `runtime` in `directory`, followed.
    pub(crate) fn at(runtime: Option<RuntimeToken>, directory: String) -> Self {
        Self {
            runtime,
            directory: Some(directory),
            pending: None,
            lost_among: Vec::new(),
            lost_unbounded: false,
        }
    }

    /// The record of `record`'s current runtime, which starts in the workdir
    /// when the runtime has none yet.
    pub(crate) fn current(record: &mut SessionRecord) -> &mut Self {
        let runtime = record.runtime.runtime_token();
        let workdir = record.session.workdir.clone();
        let shell = record
            .engram
            .shell_directory
            .get_or_insert_with(|| Self::at(runtime.clone(), workdir.clone()));
        if shell.runtime != runtime {
            *shell = Self::at(runtime, workdir);
        }
        shell
    }

    /// TermAl can no longer follow the shell: it may be where it was, where a
    /// move pending now leads, at any place it was already lost among, or at
    /// one of `targets` (resolved places), each kept once however it is
    /// spelled (`engram_exact_path_key`: a workdir and its resolved form);
    /// anywhere instead when `computed` (a change named a target TermAl cannot
    /// read or place), or once the places grow past `ENGRAM_LOST_PLACES_LIMIT`,
    /// which keeps a long-lost shell from being judged against ever more
    /// places. A shell that may be anywhere keeps no places: none can narrow
    /// it until TermAl follows it again (`anchor`).
    pub(crate) fn lose(&mut self, targets: Vec<String>, computed: bool) {
        let mut among = std::mem::take(&mut self.lost_among);
        among.extend(self.directory.take());
        if let Some((_, target)) = self.pending.take() {
            match target {
                Some(target) => among.push(target),
                None => self.lost_unbounded = true,
            }
        }
        among.extend(targets);
        among.sort_by_cached_key(|place| engram_exact_path_key(FsPath::new(place)));
        among.dedup_by_key(|place| engram_exact_path_key(FsPath::new(place)));
        self.lost_unbounded |= computed || among.len() > ENGRAM_LOST_PLACES_LIMIT;
        if self.lost_unbounded {
            among.clear();
        }
        self.lost_among = among;
    }

    /// TermAl follows the shell again, in `directory`.
    pub(crate) fn anchor(&mut self, directory: String) {
        self.directory = Some(directory);
        self.lost_among.clear();
        self.lost_unbounded = false;
    }
}

/// What a command line does to the directory of the shell running it, as far
/// as TermAl can follow (`engram_shell_move`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum EngramShellMove {
    /// No command of the line changes directory.
    Stays,
    /// The line starts by changing to this literal directory, and changes it
    /// nowhere else.
    To(String),
    /// A command changes directory where TermAl cannot follow.
    Lost,
}

/// Commands that change the directory of the shell running them: `cd`,
/// `chdir`, `pushd`, `popd`, and PowerShell's `Set-Location` (`sl`),
/// `Push-Location` and `Pop-Location`.
const ENGRAM_DIRECTORY_CHANGES: [&str; 8] = [
    "cd",
    "chdir",
    "pushd",
    "popd",
    "set-location",
    "sl",
    "push-location",
    "pop-location",
];

/// What `line` does to the directory of the shell that runs it. Only the
/// line's own commands count: a script it hands to another shell, quoted
/// (`bash -lc 'cd x && …'`), runs there, and that directory ends with it. A
/// line that starts with `cd DIR` (`Set-Location DIR`, `pushd DIR`) for a
/// literal DIR, and changes directory nowhere else, moves the shell to DIR.
/// Any other change is one TermAl cannot follow: one with no directory or a
/// computed one (`cd`, `cd -`, `cd ~/x`, `cd $DIR`, PowerShell's `cd..` and
/// `cd\`, a drive switch such as `D:`), one back through a
/// stack (`popd`), one after another command, one in a group, subshell,
/// pipeline or background job (which may or may not persist), and `eval`. A
/// change made by a script the line runs or sources is not seen.
pub(crate) fn engram_shell_move(line: &str) -> EngramShellMove {
    let Some(EngramShellCommands {
        written: commands,
        bash: bash_commands,
        grouped,
    }) = engram_shell_commands(line)
    else {
        return EngramShellMove::Lost;
    };
    let as_bash = bash_commands.first();
    // Every word counts, not only a command's first: a keyword (`then cd x`,
    // `do cd x`), a wrapper (`xargs cd`) or anything else may stand before
    // a command that changes directory; a shortcut such as `cd..` counts in
    // command position only (`engram_word_changes_directory`). Both readings
    // count.
    let count = |commands: &[Vec<String>]| {
        commands
            .iter()
            .map(|words| {
                (0..words.len())
                    .filter(|&index| engram_word_changes_directory(words, index))
                    .count()
            })
            .sum::<usize>()
    };
    let changes = count(&commands).max(count(&bash_commands));
    match (changes, commands.first()) {
        (0, _) => EngramShellMove::Stays,
        (1, Some(first)) if !grouped && engram_word_changes_directory(first, 0) => {
            match first.as_slice() {
                [program, directory]
                    if engram_change_names_target(program)
                        && engram_literal_directory(directory)
                        && as_bash == Some(first) =>
                {
                    EngramShellMove::To(directory.clone())
                }
                _ => EngramShellMove::Lost,
            }
        }
        _ => EngramShellMove::Lost,
    }
}

/// Whether `word` names a command that changes the directory of the shell
/// running it (`ENGRAM_DIRECTORY_CHANGES`), or `eval`, which may.
pub(crate) fn engram_changes_directory(word: &str) -> bool {
    let program = engram_program_name(word);
    program == "eval" || ENGRAM_DIRECTORY_CHANGES.contains(&program.as_str())
}

/// Whether the word at `index` of a command's `words` changes the directory
/// of the shell running it: a command that does (`engram_changes_directory`)
/// wherever it stands, since a keyword or a wrapper may stand before it, and
/// a shortcut (`engram_directory_shortcut`) in command position
/// (`engram_command_position`), the only place a shell runs one: as an
/// argument (`git add cd/deploy.yml`) it is a path.
pub(crate) fn engram_word_changes_directory(words: &[String], index: usize) -> bool {
    engram_changes_directory(&words[index])
        || (engram_directory_shortcut(&words[index])
            && engram_command_position(words) == Some(index))
}

/// Whether `word`, run as a command, changes directory without a target
/// word: PowerShell's `cd..`, `cd\` and `cd~` functions and its drive
/// functions (`D:`), and cmd's `cd` or `chdir` written against its target
/// (`cd..`, `chdir\x`, `cd/d`, and after cmd's `=` or `,` separators, `cd=..`,
/// `cd,..`) and drive switch (`D:`). A word bash reads as a file to run is
/// not one, though it starts alike (`cd.log`, a script under a `cd`
/// directory such as `cd/deploy.sh`): of the forms with a forward slash only
/// cmd's `cd/d` counts.
pub(crate) fn engram_directory_shortcut(word: &str) -> bool {
    let word = word.to_ascii_lowercase();
    matches!(word.as_bytes(), [drive, b':'] if drive.is_ascii_alphabetic())
        || ["cd", "chdir"].iter().any(|change| {
            word.strip_prefix(change).is_some_and(|rest| {
                matches!(rest, "." | "~" | "/d")
                    || rest.starts_with(['\\', '=', ','])
                    || rest.starts_with("..")
                    || rest.starts_with(".\\")
            })
        })
}

/// Whether the directory change `word` (`engram_changes_directory`) leads
/// where the word after it names: not back through a stack (`popd`), not
/// `eval`, and not a shortcut that names its own place
/// (`engram_directory_shortcut`).
pub(crate) fn engram_change_names_target(word: &str) -> bool {
    !engram_directory_shortcut(word)
        && !matches!(
            engram_program_name(word).as_str(),
            "popd" | "pop-location" | "eval"
        )
}

/// The commands of a line as its shell runs them (`engram_shell_commands`).
pub(crate) struct EngramShellCommands {
    /// Each command's words as written, `builtin` and `command` taken away.
    pub(crate) written: Vec<Vec<String>>,
    /// The same commands as bash reads them, backslash escapes taken away: a
    /// target bash reads otherwise than it is written (an unquoted
    /// backslash) names a directory TermAl cannot be sure of, and an escaped
    /// name (`c\d`) is a directory change all the same.
    pub(crate) bash: Vec<Vec<String>>,
    /// Whether a group, subshell, pipeline or background job (which may or
    /// may not persist a change of directory) split the line.
    pub(crate) grouped: bool,
}

/// The commands of `line`, split at `;`, `&&`, `||` and line breaks, and at a
/// group, subshell, pipeline or background job; `None` for a line with an
/// unclosed quote.
pub(crate) fn engram_shell_commands(line: &str) -> Option<EngramShellCommands> {
    let mut segments = vec![String::new()];
    let mut grouped = false;
    let mut quote = None;
    let mut previous = None;
    let mut chars = line.chars().peekable();
    while let Some(character) = chars.next() {
        let current = segments.last_mut().expect("a segment");
        match (quote, character) {
            (None, '\'' | '"') => {
                quote = Some(character);
                current.push(character);
            }
            (Some(open), close) if open == close => {
                quote = None;
                current.push(close);
            }
            (Some(_), other) => current.push(other),
            // A redirection (`2>&1`, `&>`), not an operator.
            (None, '&') if matches!(previous, Some('>' | '<')) || chars.peek() == Some(&'>') => {
                current.push('&');
            }
            (None, '&' | '|') if chars.peek() == Some(&character) => {
                chars.next();
                segments.push(String::new());
            }
            // A background job or a pipeline element runs apart from the
            // shell in bash, but not in PowerShell.
            (None, '&' | '|' | '(' | ')' | '{' | '}' | '`') => {
                grouped = true;
                segments.push(String::new());
            }
            (None, ';' | '\n' | '\r') => segments.push(String::new()),
            (None, other) => current.push(other),
        }
        previous = Some(character);
    }
    if quote.is_some() {
        return None;
    }
    // `builtin cd` and `command cd` are `cd`.
    let command_words = |words: Vec<String>| {
        let skip = words
            .iter()
            .take_while(|word| matches!(word.as_str(), "builtin" | "command"))
            .count();
        words[skip..].to_vec()
    };
    let read = |bash: bool| {
        segments
            .iter()
            .filter_map(|segment| engram_shell_words_as(segment, bash))
            .map(command_words)
            .filter(|words| !words.is_empty())
            .collect::<Vec<_>>()
    };
    Some(EngramShellCommands {
        written: read(false),
        bash: read(true),
        grouped,
    })
}

/// Whether a `cd` argument names one directory as written: not a flag, a
/// home `~`, a variable or a glob, which the shell would expand, and not a
/// network path, which TermAl does not resolve (`engram_network_path`).
pub(crate) fn engram_literal_directory(directory: &str) -> bool {
    !directory.is_empty()
        && !directory.starts_with(['-', '~'])
        && !directory.contains(['$', '%', '!', '`', '*', '?', '['])
        && !engram_network_path(directory)
}

/// Whether `path` names a network location (`\\server\share`,
/// `//server/share`, `\\?\UNC\server\share`) or may lead to one. Resolving
/// one can block for a network timeout, and TermAl resolves paths on the
/// runtime's event reader, so such a path is taken to lead out of any
/// worktree without being resolved. A Windows verbatim path is local only
/// when it names a drive (`\\?\C:\…`, the form a resolved path takes); any
/// other (`\\?\UNC\…`, `\\?\GLOBALROOT\Device\Mup\…`, `\\?\Mup\…`) may reach
/// a share, as a device path (`\\.\…`) may. A local volume mounted without a
/// letter (`\\?\Volume{…}\`) counts too, conservatively: a shell there is
/// taken as lost and a test there gets no credit, and nothing is resolved.
/// Not caught: a drive letter mapped to a share (`Z:\`) looks local here and
/// is resolved, which can block as a network path would, since TermAl does
/// not ask the system which drives are remote.
pub(crate) fn engram_network_path(path: &str) -> bool {
    let path = path.replace('\\', "/");
    match path.strip_prefix("//?/") {
        Some(verbatim) => {
            let bytes = verbatim.as_bytes();
            !(bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':')
        }
        None => path.starts_with("//"),
    }
}

/// Whether `path` is Git Bash's MSYS spelling of a Windows drive (`/c`, or
/// `/c/github/x` for `C:/github/x`): only on Windows, where Git Bash spells a
/// drive so; on another system `/c/…` is a path of its own.
pub(crate) fn engram_is_msys_drive_path(path: &str) -> bool {
    let bytes = path.as_bytes();
    cfg!(windows)
        && bytes.len() >= 2
        && bytes[0] == b'/'
        && bytes[1].is_ascii_alphabetic()
        && (bytes.len() == 2 || bytes[2] == b'/')
}

/// `path` as Windows names it when Git Bash spells a drive the MSYS way
/// (`engram_is_msys_drive_path`), as Claude's shell on Windows does;
/// unchanged on other systems and for any other path.
pub(crate) fn engram_msys_drive_path(path: &str) -> std::borrow::Cow<'_, str> {
    if engram_is_msys_drive_path(path) {
        let drive = char::from(path.as_bytes()[1]).to_ascii_uppercase();
        let rest = &path[2..];
        return std::borrow::Cow::Owned(format!(
            "{drive}:{}",
            if rest.is_empty() { "/" } else { rest }
        ));
    }
    std::borrow::Cow::Borrowed(path)
}

/// The directory a shell at `from` is in after `cd TO`: `from` is a known
/// place, or `None` when TermAl lost the shell, which only an absolute TO
/// leaves (on Windows, Git Bash's `/c/…` for `C:/…` is absolute). The
/// resolved path, when it is an existing directory; `None` otherwise, or for
/// a network place, which is never resolved, since then TermAl cannot say
/// where the shell is. A shell takes a `..` in a `cd` against the path as
/// written (bash's logical `cd`), where the file system takes it after
/// following a link (`/other/link/..` is `/other` to bash, but the link
/// target's parent on disk): where the two disagree, TermAl cannot say which
/// the shell did, so `None`.
pub(crate) fn engram_resolve_shell_move(from: Option<&str>, to: &str) -> Option<String> {
    let to = engram_msys_drive_path(to);
    let to = FsPath::new(to.as_ref());
    let target = if to.is_absolute() {
        to.to_path_buf()
    } else {
        FsPath::new(from?).join(to)
    };
    // A network place is never resolved (`engram_network_path`).
    if engram_network_path(&target.to_string_lossy()) {
        return None;
    }
    let climbs = target
        .components()
        .any(|component| matches!(component, std::path::Component::ParentDir));
    let physical = std::fs::canonicalize(&target).ok()?;
    if climbs && std::fs::canonicalize(engram_lexical_path(&target)).ok()? != physical {
        return None;
    }
    physical
        .is_dir()
        .then(|| physical.to_string_lossy().into_owned())
}

/// `path` with its `.` and `..` steps taken by name, as a shell's logical
/// `cd` takes them, without following any link.
pub(crate) fn engram_lexical_path(path: &FsPath) -> PathBuf {
    let mut lexical = PathBuf::new();
    for component in path.components() {
        match component {
            std::path::Component::ParentDir => {
                lexical.pop();
            }
            std::path::Component::CurDir => {}
            other => lexical.push(other),
        }
    }
    lexical
}

/// Where a command of `record` with runtime key `key` may run, as far as
/// TermAl knows, each directory `None` for the workdir: the one its runtime
/// reported (`cwd`, or the one an earlier start of the same key reported);
/// else the workdir, and where its runtime's shell is presumed to be, since
/// TermAl cannot tell whether that shell keeps a `cd` (Claude's does, unless
/// set to return to its project; an ACP runtime's may not). `None` when a
/// command moved that shell where TermAl cannot follow, or is moving it now.
pub(crate) fn engram_command_directories(
    record: &SessionRecord,
    key: &str,
    cwd: Option<&str>,
) -> Option<Vec<Option<String>>> {
    let engram = &record.engram;
    if let Some(reported) = cwd
        .map(str::to_owned)
        .or_else(|| engram.running_command_keys.get(key).cloned().flatten())
    {
        return Some(vec![Some(reported)]);
    }
    match &engram.shell_directory {
        Some(shell) if shell.runtime == record.runtime.runtime_token() => {
            if shell
                .pending
                .as_ref()
                .is_some_and(|(moving, _)| moving != key)
            {
                return None;
            }
            shell
                .directory
                .clone()
                .map(|directory| vec![None, Some(directory)])
        }
        _ => Some(vec![None]),
    }
}

/// Where `record`'s runtime shell is presumed to be, as a place to resolve a
/// relative `cd` of the command `key` from: `None` when TermAl lost it or
/// another command's move is pending. A repeated report of the command whose
/// move is pending resolves from where that move starts.
pub(crate) fn engram_shell_position(record: &SessionRecord, key: &str) -> Option<String> {
    match &record.engram.shell_directory {
        Some(shell) if shell.runtime == record.runtime.runtime_token() => {
            if shell
                .pending
                .as_ref()
                .is_some_and(|(moving, _)| moving != key)
            {
                None
            } else {
                shell.directory.clone()
            }
        }
        _ => Some(record.session.workdir.clone()),
    }
}

/// Records what a command line the runtime of `record` reported for its
/// command `key`, with no directory, does to its shell (`engram_shell_move`):
/// a move to `moving_to`, resolved from where the shell was, settles when the
/// command ends (`engram_settle_shell_move`); one TermAl cannot follow, or a
/// second move at once, loses the shell whether the command runs or not,
/// among the places it may then be (`EngramShellDirectory::lose`): `loss`,
/// the line's own changes resolved (`engram_line_lost_move`), for a line
/// TermAl cannot follow and for a relative `cd` of a shell it lost, which
/// may lead anywhere. An absolute one still follows the shell again once it
/// has run, unless another command's move is pending as it is reported.
/// `position` is where the shell was presumed when `moving_to` was
/// resolved (`engram_shell_position`, off the lock): a relative move
/// resolved from a place the shell is no longer presumed in (another
/// command's move became pending, or TermAl lost the shell, in between) is
/// taken as unresolved, since it may start anywhere the shell now may be.
/// Nothing when the runtime changed since `runtime` was read.
pub(crate) fn engram_note_shell_move(
    record: &mut SessionRecord,
    key: &str,
    runtime: &Option<RuntimeToken>,
    shell_move: EngramShellMove,
    (position, moving_to): (Option<&str>, Option<String>),
    loss: Option<EngramLostMove>,
) {
    if shell_move == EngramShellMove::Stays || record.runtime.runtime_token() != *runtime {
        return;
    }
    let relative = matches!(
        &shell_move,
        EngramShellMove::To(to) if !FsPath::new(engram_msys_drive_path(to).as_ref()).is_absolute()
    );
    let moving_to = moving_to
        .filter(|_| !relative || engram_shell_position(record, key).as_deref() == position);
    let shell = EngramShellDirectory::current(record);
    match (shell_move, loss) {
        // A repeated report of the same command is the same move; a move
        // TermAl resolved to one place settles when its command ends.
        (EngramShellMove::To(_), _)
            if (shell.directory.is_some() || moving_to.is_some())
                && shell
                    .pending
                    .as_ref()
                    .is_none_or(|(moving, _)| moving == key) =>
        {
            shell.pending = Some((key.to_owned(), moving_to));
        }
        // A line TermAl cannot follow, a second move at once, or a relative
        // move of a shell it lost: the shell may be where it was or where the
        // changes lead.
        (_, Some(loss)) => shell.lose(loss.targets, loss.computed),
        // The same, read before the shell changed under another command:
        // where an absolute move leads; a relative one may lead anywhere.
        (EngramShellMove::To(_), None) => {
            let unresolved = moving_to.is_none();
            shell.lose(moving_to.into_iter().collect(), unresolved);
        }
        _ => shell.lose(Vec::new(), true),
    }
}

/// The command `key` of `record` ended: a `cd` it made settles. It moved
/// the shell only when the command succeeded; a failure or an unknown end
/// may have come before or after its `cd`, which loses the shell, between
/// where it was and where the `cd` leads. A Claude Bash call launched in the
/// background (`run_in_background`, which its result reports as
/// `EngramCommandExit::NotFinished`) runs in a shell of its own, as the tool
/// says in that result ("directory changes made by the backgrounded command
/// do not apply to subsequent commands"): its `cd` moves nothing, and the
/// session's shell stays where it was, still followed. Another runtime's
/// unfinished command says no such thing, so it loses the shell as before.
pub(crate) fn engram_settle_shell_move(
    record: &mut SessionRecord,
    key: &str,
    exit: Option<EngramCommandExit>,
) {
    let runtime = record.runtime.runtime_token();
    let ran_in_its_own_shell =
        record.session.agent == Agent::Claude && exit == Some(EngramCommandExit::NotFinished);
    let Some(shell) = record.engram.shell_directory.as_mut() else {
        return;
    };
    if shell.runtime != runtime
        || !shell
            .pending
            .as_ref()
            .is_some_and(|(moving, _)| moving == key)
    {
        return;
    }
    let (_, target) = shell.pending.take().expect("a pending move");
    if ran_in_its_own_shell {
        return;
    }
    let moved = matches!(
        exit,
        Some(EngramCommandExit::Code(0) | EngramCommandExit::ReportedSuccess)
    );
    match (moved, target) {
        (true, Some(target)) => shell.anchor(target),
        // It moved the shell somewhere TermAl could not resolve as the line
        // was reported (a directory the command made first, say): anywhere,
        // until TermAl follows the shell again. It is not resolved now, which
        // would read the file system under the state lock.
        (true, None) => shell.lose(Vec::new(), true),
        (false, target) => {
            let unresolved = target.is_none();
            shell.lose(target.into_iter().collect(), unresolved);
        }
    }
}

/// `engram_check_worktree_in` from every directory the command may run in
/// (`engram_command_directories`, `None` when TermAl lost its shell): the
/// target from the last, the presumed place of its runtime's shell, when
/// every one names the worktree the check is credited to (`credit_root`, else
/// the session's) and none names a place outside it. A one-call line
/// (`pushd "DIR" && TEST`, `EngramCheckCommand::directory`) runs its test in
/// DIR wherever its shell was, so that directory alone is judged.
pub(crate) fn engram_check_worktree_from(
    check: &EngramCheckCommand,
    workdir: &FsPath,
    directories: Option<&[Option<String>]>,
    credit_root: Option<(&FsPath, &str)>,
) -> Option<EngramCheckTarget> {
    engram_check_target_from(check, workdir, directories, |cwd| {
        engram_check_worktree_in(check, workdir, cwd, credit_root)
    })
}

/// Without a validated check target, only an absolute focused launcher can
/// establish a linked stage root independently of the shell cwd. A retained
/// claim alone must not place an unowned full launch in that checkout.
/// Keep the session checkout fallback for artifacts actually produced there.
pub(crate) fn engram_observed_check_root(
    check: &EngramCheckCommand,
    workdir: &FsPath,
    directories: Option<&[Option<String>]>,
    source_root: Option<&EngramWorkSourceRoot>,
) -> Option<PathBuf> {
    let named = source_root
        .filter(|_| {
            check.argv.get(2).is_some_and(|mode| mode == "focused")
                && engram_has_absolute_launcher_script(check)
        })
        .map(|root| (FsPath::new(&root.root), root.common_dir_key.as_str()));
    engram_check_worktree_from(check, workdir, directories, named)
        .or_else(|| {
            named?;
            engram_check_worktree_from(check, workdir, directories, None)
        })
        .map(|target| target.root)
}

pub(crate) fn engram_launcher_observation_worktree(
    check: &EngramCheckCommand,
    workdir: &FsPath,
    directories: Option<&[Option<String>]>,
    source_root: Option<&EngramWorkSourceRoot>,
) -> Option<EngramCheckTarget> {
    let credit_root =
        source_root.map(|root| (FsPath::new(&root.root), root.common_dir_key.as_str()));
    engram_check_target_from(check, workdir, directories, |cwd| {
        if engram_has_absolute_launcher_script(check) {
            // Absolute launcher invocations (whether direct or paired with an
            // explicit `pushd "DIR" && ...`) must prove both script-root
            // resolution and stage-argument containment so nested/linked scripts
            // and cross-worktree stage arguments cannot earn named-root credit.
            let target = engram_check_worktree_in(check, workdir, cwd, credit_root)?;
            let expected = credit_root.map_or_else(
                || engram_worktree_root_path(workdir),
                |(root, _)| root.to_path_buf(),
            );
            return engram_dart_worktree_matches(&expected, &target.root).then_some(target);
        }
        engram_check_directory_target(workdir, cwd, credit_root, true)
    })
}

/// Compare canonical native paths for Dart run custody. The display key
/// folds literal Unix backslashes into separators.
pub(crate) fn engram_dart_worktree_matches(expected: &FsPath, observed: &FsPath) -> bool {
    if [expected, observed]
        .iter()
        .any(|path| !path.is_absolute() || engram_network_path(&path.to_string_lossy()))
    {
        return false;
    }
    matches!(
        (fs::canonicalize(expected), fs::canonicalize(observed)),
        (Ok(expected), Ok(observed)) if expected == observed
    )
}

/// A possible writer can overlap another session's check even when its
/// script spelling is insufficient for verification. Follow only local paths.
pub(crate) fn engram_launcher_writer_worktree(script: &FsPath) -> Option<PathBuf> {
    let script = engram_resolve_local_path(None, script, true)?;
    engram_local_worktree_root(script.parent()?)
}

/// Resolve a relative launcher in a possible shell directory. Even if the
/// script has disappeared, its known directory still identifies a checkout.
pub(crate) fn engram_relative_launcher_writer_worktree(
    workdir: &FsPath,
    directory: Option<&str>,
    script: &FsPath,
) -> Option<PathBuf> {
    let cwd = directory.map(engram_msys_drive_path);
    let path = cwd.as_deref().map_or(workdir, FsPath::new);
    let base = Some(workdir);
    let resolved = engram_resolve_local_path(base, path, true)?;
    if !resolved.is_dir() {
        return None;
    }
    // As for a shell move, logical and physical climbs must agree.
    if path.components().any(|step| step == Component::ParentDir)
        && engram_resolve_local_path(None, &engram_lexical_join_steps(base, path)?, true)?
            != resolved
    {
        return None;
    }
    let script = engram_canonical_local_path(Some(&resolved), script)?;
    engram_local_worktree_root(script.parent()?)
}

/// Resolves a canonical local absolute launcher script path
/// (`<worktree>/scripts/test-launcher.mjs`) to its exact Git worktree root.
/// Fails closed on network paths, escaping symlinks/junctions, missing files,
/// non-regular files, or scripts inside a nested subdirectory.
pub(crate) fn engram_resolve_absolute_launcher_script_root(script: &str) -> Option<PathBuf> {
    if !engram_is_absolute_launcher_script(script) {
        return None;
    }
    let path = FsPath::new(script);
    if engram_is_untrusted_link_target(path) {
        return None;
    }
    let canonical_script = engram_resolve_local_path(None, path, false)?;
    let metadata = fs::symlink_metadata(&canonical_script).ok()?;
    if !metadata.is_file() || workspace_path_is_link_or_reparse(&canonical_script, &metadata) {
        return None;
    }
    if canonical_script.file_name().and_then(|name| name.to_str()) != Some("test-launcher.mjs") {
        return None;
    }
    let scripts_dir = canonical_script.parent()?;
    if scripts_dir.file_name().and_then(|name| name.to_str()) != Some("scripts") {
        return None;
    }
    let derived_root = scripts_dir.parent()?;
    if !engram_is_local_regular_dir(derived_root) {
        return None;
    }
    let lexical_scripts = path.parent()?;
    let lexical_scripts_meta = fs::symlink_metadata(lexical_scripts).ok()?;
    if !lexical_scripts_meta.is_dir()
        || workspace_path_is_link_or_reparse(lexical_scripts, &lexical_scripts_meta)
    {
        return None;
    }
    let lexical_root = engram_resolve_local_path(None, lexical_scripts.parent()?, true)?;
    if !engram_fallback_same_root(&lexical_root, derived_root) {
        return None;
    }
    let worktree_root = engram_local_worktree_root(derived_root)?;
    engram_fallback_same_root(&worktree_root, derived_root).then_some(worktree_root)
}

/// Whether `check` invokes `node` on a lexically absolute launcher script path.
pub(crate) fn engram_has_absolute_launcher_script(check: &EngramCheckCommand) -> bool {
    check.program == "node"
        && matches!(
            check.argv.get(2).map(String::as_str),
            Some("focused" | "full" | "live")
        )
        && check
            .argv
            .get(1)
            .is_some_and(|script| engram_is_absolute_launcher_script(script))
}

/// For a simple direct launcher invocation (`node "<root>/scripts/test-launcher.mjs" focused|full|live ...`)
/// without an explicit `pushd` one-call directory, returns the canonical Git worktree root that
/// `scripts/test-launcher.mjs` itself sets as its repository and stage cwd.
pub(crate) fn engram_absolute_launcher_script_root(check: &EngramCheckCommand) -> Option<PathBuf> {
    if !check.simple || check.directory.is_some() || !engram_has_absolute_launcher_script(check) {
        return None;
    }
    let line = engram_check_line(&check.normalized, check.simple);
    if engram_has_unquoted_expression(line) {
        return None;
    }
    let root = engram_resolve_absolute_launcher_script_root(check.argv.get(1)?)?;
    if check.dialect == EngramShellDialect::Unknown {
        let bash_words = engram_shell_words_as(line, true)?;
        let bash_root = engram_resolve_absolute_launcher_script_root(bash_words.get(1)?)?;
        if !engram_fallback_same_root(&bash_root, &root) {
            return None;
        }
    }
    Some(root)
}

fn engram_check_target_from(
    check: &EngramCheckCommand,
    workdir: &FsPath,
    directories: Option<&[Option<String>]>,
    resolve: impl Fn(Option<&str>) -> Option<EngramCheckTarget>,
) -> Option<EngramCheckTarget> {
    if let Some(directory) = check.directory.as_deref() {
        let directory = engram_resolve_shell_move(None, directory)?;
        return resolve(Some(&directory));
    }
    if engram_has_absolute_launcher_script(check) {
        // Never fall back to shell cwd when a lexically absolute launcher script
        // fails filesystem root resolution (nested/linked/missing/compound).
        let script_root = engram_absolute_launcher_script_root(check)?;
        // The launcher sets its stage cwd from import.meta.url. Independently
        // require one known shell origin in the session or launcher checkout.
        let [cwd] = directories? else { return None };
        if !workdir.is_absolute() {
            return None;
        }
        let session = engram_resolve_local_path(None, workdir, true)?;
        let start = match cwd {
            None => session.clone(),
            Some(cwd) if !cwd.trim().is_empty() => {
                engram_resolve_local_path(Some(&session), FsPath::new(cwd), true)?
            }
            Some(_) => return None,
        };
        let origin = engram_local_worktree_root(&start)?;
        if !engram_is_local_regular_dir(&start)
            || (origin != script_root && origin != engram_local_worktree_root(&session)?)
        {
            return None;
        }
        let script_root = script_root.to_string_lossy().into_owned();
        return resolve(Some(&script_root));
    }
    let mut target = None;
    for directory in directories? {
        target = Some(resolve(directory.as_deref())?);
    }
    target
}

/// Whether `line` holds, outside quotes, syntax a shell evaluates rather
/// than passing on as written: a group, block or expression (`(…)`, `{a,b}`,
/// PowerShell's `(…)`), an escape (`` ` ``, cmd's `^`), or a PowerShell splat
/// or array (`@` starting a word). TermAl cannot read such an argument the
/// way the shell will.
pub(crate) fn engram_has_unquoted_expression(line: &str) -> bool {
    let mut quote = None;
    let mut word_start = true;
    for character in line.chars() {
        match (quote, character) {
            (None, '\'' | '"') => quote = Some(character),
            (Some(open), close) if open == close => quote = None,
            (Some(_), _) => {}
            (None, '(' | ')' | '{' | '}' | '`' | '^') => return true,
            (None, '@') if word_start => return true,
            _ => {}
        }
        word_start = quote.is_none() && character.is_whitespace();
    }
    false
}

/// Where a recognised check ran and what it is credited to: the worktree
/// root, and the directory the command ran in. `common_dir_key` is set when
/// the root is the turn's named source root (`engram/source/roots.rs`), whose
/// snapshots are taken on exactly that path and never on an ancestor's.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct EngramCheckTarget {
    pub(crate) root: PathBuf,
    pub(crate) directory: PathBuf,
    pub(crate) common_dir_key: Option<String>,
}

impl EngramCheckTarget {
    /// Where the check's snapshots are taken.
    pub(crate) fn basis_place(&self) -> EngramBasisPlace {
        let root = self.root.to_string_lossy().into_owned();
        match &self.common_dir_key {
            Some(common_dir_key) => EngramBasisPlace::Named {
                root,
                common_dir_key: common_dir_key.clone(),
            },
            None => EngramBasisPlace::Workdir(root),
        }
    }
}

/// Where a recognised check ran, when TermAl can tell it tested the
/// session's own worktree: the command runs in that worktree (in `cwd` when
/// the runtime reports one, relative to the session's `workdir`), and no
/// argument names a place outside it. Every argument, what follows each `=`
/// in it (`--flag=value`, `--override-ini=testpaths=../x`) and the value
/// attached to a one-letter option (`-c../x.ini`) is resolved as a path from
/// the command's directory (`engram_argument_values`); one
/// that leads out of the worktree, as an absolute path, a `..` climb or a
/// symbolic link, names what the command tested there, and so may one
/// starting at a home `~` or holding a variable anywhere (`tests/${SUITE}`,
/// `%SUITE%`, cmd's delayed `!SUITE!`, `$env:SUITE`), whose value TermAl
/// cannot see. Each argument is
/// judged as the shell running the line passes it on (bash drops its
/// backslash escapes; a line no wrapper names is read both ways), and so is
/// each piece of a comma list (a PowerShell array passes each as its own
/// argument); a line holding syntax a shell evaluates rather than passing on as
/// written (`engram_has_unquoted_expression`) is not read at all. `None` for
/// any of these: the result would be credited to a worktree the command may
/// not have tested, so no check is kept. A runner that tests something it finds by name (an import
/// path, an installed package) is taken to test the worktree it runs in. The
/// test launcher's `--engram-binary` names the pinned binary a live run
/// uses, not what it tests, so its value may lie anywhere. This touches the
/// file system, so it runs off the state lock.
#[cfg(test)]
pub(crate) fn engram_check_worktree(
    check: &EngramCheckCommand,
    workdir: &FsPath,
    cwd: Option<&str>,
) -> Option<EngramCheckTarget> {
    engram_check_worktree_in(check, workdir, cwd, None)
}

/// [`engram_check_worktree`], credited to `credit_root` (the root and its
/// repository's common-directory key) when the turn's claim names a source
/// root (`engram/source/roots.rs`): the command is still read from the
/// session's `workdir`, where its runtime runs it, but it counts only when it
/// ran in that root. `None` credits the session's own worktree.
pub(crate) fn engram_check_worktree_in(
    check: &EngramCheckCommand,
    workdir: &FsPath,
    cwd: Option<&str>,
    credit_root: Option<(&FsPath, &str)>,
) -> Option<EngramCheckTarget> {
    let target = engram_check_directory_target(workdir, cwd, credit_root, false)?;
    let EngramCheckTarget {
        root, directory, ..
    } = &target;
    let root_key = engram_exact_path_key(root);
    let line = engram_check_line(&check.normalized, check.simple);
    // Qualified pipes already passed this check in the same Bash scan that
    // produced argv, including escaped quotes. Do not reinterpret that proof
    // with the legacy quote-toggle reader.
    if !check.literal_pipe && engram_has_unquoted_expression(line) {
        return None;
    }
    // Each argument as the shell running the line passes it on, which is
    // what the runner resolves: bash takes its backslash escapes away
    // (`lin\ked` is `linked`), PowerShell and cmd keep them (Windows paths).
    // A line no wrapper names may run under either, so both readings count.
    let readings = if check.literal_pipe {
        vec![check.argv.clone()]
    } else {
        match check.dialect {
            EngramShellDialect::Bash => {
                // Always re-decode `line` with Bash escape rules (whether the
                // check came from `engram_check_command` or `engram_observed_focused_launch`),
                // stripping only validated leading env assignments on launch-only
                // focused invocations so `words[1]` stays the launcher script.
                let spans = engram_shell_word_spans_as(line, true)?;
                let skip = if engram_is_launch_only_focused_command(
                    &check.program,
                    check.argv.get(1..).unwrap_or(&[]),
                ) {
                    engram_focused_launch_env_prefix_len(line, EngramShellDialect::Bash, &spans)?
                } else {
                    0
                };
                vec![spans.into_iter().skip(skip).map(|(_, word)| word).collect()]
            }
            EngramShellDialect::PowerShell | EngramShellDialect::Cmd => {
                vec![check.argv.clone()]
            }
            EngramShellDialect::Unknown => {
                vec![check.argv.clone(), engram_shell_words_as(line, true)?]
            }
        }
    };
    let has_absolute_script = engram_has_absolute_launcher_script(check);
    if has_absolute_script
        && check.dialect != EngramShellDialect::Bash
        && super::recognition::engram_has_typographic_quote(line)
    {
        return None;
    }
    // `scripts/test-launcher.mjs` sets its repository and stage cwd to its own
    // derived worktree root (`root`), never the caller's shell subdirectory
    // (`directory`). Resolve stage arguments from `root` for absolute launcher
    // invocations so parent-relative paths under a `pushd <subdir>` cannot
    // escape the worktree at execution.
    let argument_base = if has_absolute_script {
        root.as_path()
    } else {
        directory.as_path()
    };
    let leads_out = |value: &str| {
        value.starts_with('~')
            // A variable: bash's or PowerShell's `$`, cmd's `%VAR%` and its
            // delayed `!VAR!` (under `/v:on`).
            || value.contains(['$', '%', '!'])
            || engram_network_path(value)
            || (!value.is_empty()
                && !engram_path_within(
                    &engram_exact_path_key(&engram_canonical_path(&argument_base.join(value))),
                    &root_key,
                ))
    };
    // A node selector (`tests/test_x.py::test_ok`) names its file before the
    // `::`, which may itself be a link; PowerShell passes each piece of an
    // array (`a,b`) as its own argument.
    let escapes = |value: &str| {
        std::iter::once(value).chain(value.split(',')).any(|value| {
            leads_out(value)
                || value
                    .split_once("::")
                    .is_some_and(|(file, _)| leads_out(file))
        })
    };
    const PINNED_BINARY_FLAG: &str = "--engram-binary";
    let launcher = check.program == "node";
    let named_elsewhere = readings.iter().any(|words| {
        if has_absolute_script {
            let script_matches_root = words
                .get(1)
                .and_then(|script| engram_resolve_absolute_launcher_script_root(script))
                .is_some_and(|resolved| engram_exact_path_key(&resolved) == root_key);
            if !script_matches_root {
                return true;
            }
            return words.iter().enumerate().skip(2).any(|(index, word)| {
                let pinned_binary = launcher
                    && (words[index - 1] == PINNED_BINARY_FLAG
                        || word.starts_with(&format!("{PINNED_BINARY_FLAG}=")));
                !pinned_binary && engram_argument_values(word).into_iter().any(escapes)
            });
        }
        words.iter().enumerate().skip(1).any(|(index, word)| {
            let pinned_binary = launcher
                && (words[index - 1] == PINNED_BINARY_FLAG
                    || word.starts_with(&format!("{PINNED_BINARY_FLAG}=")));
            !pinned_binary && engram_argument_values(word).into_iter().any(escapes)
        })
    });
    (!named_elsewhere).then_some(target)
}

fn engram_check_directory_target(
    workdir: &FsPath,
    cwd: Option<&str>,
    credit_root: Option<(&FsPath, &str)>,
    native_worktree: bool,
) -> Option<EngramCheckTarget> {
    // The runtime's reported directory is relative to its session workdir.
    // Check both before asking the filesystem to resolve them.
    let directory = cwd.map_or_else(|| workdir.to_path_buf(), |cwd| workdir.join(cwd));
    if engram_network_path(&workdir.to_string_lossy())
        || engram_network_path(&directory.to_string_lossy())
    {
        return None;
    }
    // Case-sensitive volumes can hold two differently cased worktree paths.
    let root = credit_root.map_or_else(
        || engram_worktree_root_path(workdir),
        |(root, _)| root.to_path_buf(),
    );
    let actual_root = engram_worktree_root_path(&directory);
    let same_root = if native_worktree {
        engram_dart_worktree_matches(&root, &actual_root)
    } else {
        engram_exact_path_key(&actual_root) == engram_exact_path_key(&root)
    };
    if !same_root {
        return None;
    }
    Some(EngramCheckTarget {
        root,
        directory,
        common_dir_key: credit_root.map(|(_, common_dir_key)| common_dir_key.to_owned()),
    })
}

/// Every value `word` may hand a runner: the word itself, the value attached
/// to a one-letter option (`engram_attached_option_value`), what follows each
/// `=` in either, since an option may carry a setting whose value is itself a
/// path (`--override-ini=testpaths=../other`), and each item of any of them
/// read as a list, since a setting may hold several paths (pytest splits
/// `testpaths` on whitespace; a path list may use `;`).
fn engram_argument_values(word: &str) -> Vec<&str> {
    let mut values = Vec::new();
    for value in std::iter::once(word).chain(engram_attached_option_value(word)) {
        values.push(value);
        values.extend(value.match_indices('=').map(|(at, _)| &value[at + 1..]));
    }
    let items = values
        .iter()
        .flat_map(|value| {
            value.split(|character: char| character.is_whitespace() || character == ';')
        })
        .filter(|item| !item.is_empty())
        .collect::<Vec<_>>();
    values.extend(items);
    values
}

/// The value `word` attaches to a one-letter option (`../x.ini` in
/// `-c../x.ini`, pytest's `-c ../x.ini`), which a runner may read as that
/// option's argument; `None` for any other word. A cluster of flags (`-vx`)
/// reads as one too, which only ever makes a check less likely.
fn engram_attached_option_value(word: &str) -> Option<&str> {
    let rest = word.strip_prefix('-')?;
    let mut chars = rest.chars();
    chars
        .next()
        .filter(char::is_ascii_alphabetic)
        .map(|_| chars.as_str())
        .filter(|value| !value.is_empty())
}

// ---------------------------------------------------------------------------
// Additive, self-contained linked-worktree observation fallback for typed
// causal launcher requests (`--request-message-id`). Never supplies local
// Engram verification targets or credit, and never alters the shared
// recognition/credit helpers above.
// ---------------------------------------------------------------------------

/// Maximum size in bytes of a Git metadata pointer file (`.git`, `commondir`,
/// `gitdir`) read by the linked-worktree observation fallback.
const ENGRAM_GIT_METADATA_MAX_BYTES: usize = 4096;

/// Maximum number of local symlink/reparse hops followed while validating a
/// local path before touching remote destinations (network shares, mapped
/// network drives, or device namespaces).
const ENGRAM_LOCAL_LINK_MAX_HOPS: usize = 16;

/// Classifies a Windows drive letter using the local kernel drive table
/// (`GetDriveTypeW`) without contacting remote servers, refusing mapped
/// network drives (`DRIVE_REMOTE`), `DRIVE_UNKNOWN`, and `DRIVE_NO_ROOT_DIR`
/// before any filesystem probe runs.
#[cfg(windows)]
fn engram_windows_drive_is_local(drive: u8) -> bool {
    const DRIVE_REMOVABLE: u32 = 2;
    const DRIVE_FIXED: u32 = 3;
    const DRIVE_CDROM: u32 = 5;
    const DRIVE_RAMDISK: u32 = 6;
    let letter = drive.to_ascii_uppercase();
    if !letter.is_ascii_uppercase() {
        return false;
    }
    let root: [u16; 4] = [u16::from(letter), u16::from(b':'), u16::from(b'\\'), 0];
    let drive_type =
        unsafe { windows_sys::Win32::Storage::FileSystem::GetDriveTypeW(root.as_ptr()) };
    matches!(
        drive_type,
        DRIVE_REMOVABLE | DRIVE_FIXED | DRIVE_CDROM | DRIVE_RAMDISK
    )
}

#[cfg(not(windows))]
fn engram_windows_drive_is_local(_drive: u8) -> bool {
    true
}

fn engram_path_drive_is_local(path: &FsPath, drive_is_local: &mut impl FnMut(u8) -> bool) -> bool {
    match path.components().next() {
        Some(Component::Prefix(prefix)) => match prefix.kind() {
            Prefix::Disk(drive) | Prefix::VerbatimDisk(drive) => drive_is_local(drive),
            _ => false,
        },
        _ => true,
    }
}

/// Returns the root path of the configured local project named by `project_id`,
/// or `None` for remote-proxy or unassigned sessions.
pub(crate) fn engram_local_project_root(
    projects: &[Project],
    project_id: Option<&str>,
) -> Option<String> {
    project_id
        .and_then(|id| projects.iter().find(|project| project.id == id))
        .filter(|project| project.remote_id == LOCAL_REMOTE_ID)
        .map(|project| project.root_path.clone())
}

/// Pending owned path step used while walking a path component-by-component so
/// every drive prefix and link/reparse target is validated before probing the
/// filesystem or calling `canonicalize`.
enum LocalPathStep {
    Prefix { raw: OsString, drive: u8 },
    Root,
    Cur,
    Parent,
    Normal(OsString),
}

/// Whether `target` names a network share, device namespace, or non-local NT
/// prefix (`\??\UNC\...`, `\??\Volume{...}\...`) that must be rejected before
/// touching the filesystem.
pub(crate) fn engram_is_untrusted_link_target(target: &FsPath) -> bool {
    let text = target.to_string_lossy();
    if engram_network_path(&text) {
        return true;
    }
    let slash = text.replace('\\', "/");
    if let Some(nt) = slash.strip_prefix("/??/") {
        let bytes = nt.as_bytes();
        return !(bytes.len() >= 3
            && bytes[0].is_ascii_alphabetic()
            && bytes[1] == b':'
            && bytes[2] == b'/');
    }
    false
}

/// Normalizes a local Windows NT object-manager drive target (`\??\C:\...`)
/// returned by `fs::read_link` on a junction into a verbatim drive path
/// (`\\?\C:\...`). Network or non-drive `\??\` targets are rejected earlier.
fn engram_normalize_local_link_target(target: PathBuf) -> PathBuf {
    #[cfg(windows)]
    {
        if let Some(text) = target.to_str()
            && let Some(rest) = text.strip_prefix(r"\??\")
            && rest.as_bytes().len() >= 3
            && rest.as_bytes()[0].is_ascii_alphabetic()
            && rest.as_bytes()[1] == b':'
            && rest.as_bytes()[2] == b'\\'
        {
            return PathBuf::from(format!(r"\\?\{rest}"));
        }
    }
    target
}

fn engram_local_path_steps(path: &FsPath) -> Option<Vec<LocalPathStep>> {
    let mut steps = Vec::new();
    for component in path.components() {
        match component {
            Component::Prefix(prefix) => {
                let drive = match prefix.kind() {
                    Prefix::Disk(drive) | Prefix::VerbatimDisk(drive) => drive,
                    _ => return None,
                };
                steps.push(LocalPathStep::Prefix {
                    raw: prefix.as_os_str().to_os_string(),
                    drive,
                });
            }
            Component::RootDir => steps.push(LocalPathStep::Root),
            Component::CurDir => steps.push(LocalPathStep::Cur),
            Component::ParentDir => steps.push(LocalPathStep::Parent),
            Component::Normal(segment) => {
                // On Windows, `PathBuf::join` reparses a segment as an
                // independent path, so a drive-prefix-shaped interior segment
                // like `Z:bar` would replace `resolved` and probe an
                // unclassified drive. Reject any segment that does not reparse
                // as a single `Component::Normal`.
                let mut reparsed = FsPath::new(segment).components();
                if !matches!(reparsed.next(), Some(Component::Normal(_)))
                    || reparsed.next().is_some()
                {
                    return None;
                }
                steps.push(LocalPathStep::Normal(segment.to_os_string()));
            }
        }
    }
    Some(steps)
}

#[derive(Clone, Copy)]
enum LocalPathMode {
    RequireExisting { follow_final_link: bool },
    AllowMissingSuffix,
}

/// Anchors `path` against `base` (or the current directory when `base` is
/// `None`) into component steps without touching the filesystem. On Windows,
/// drive-root-relative paths (`\foo\bar`) inherit the trusted `base`'s disk
/// prefix while drive-relative paths (`C:foo`) fail closed.
fn engram_anchor_local_steps(base: Option<&FsPath>, path: &FsPath) -> Option<Vec<LocalPathStep>> {
    if engram_is_untrusted_link_target(path) {
        return None;
    }
    let path_steps = engram_local_path_steps(path)?;
    if path_steps.is_empty() {
        return None;
    }
    if path.is_absolute() {
        return Some(path_steps);
    }
    if path_steps
        .iter()
        .any(|step| matches!(step, LocalPathStep::Prefix { .. }))
    {
        // Reject drive-relative Windows spellings (`C:foo`) without a root.
        return None;
    }
    let base_owned;
    let base_path = match base {
        Some(base) => base,
        None => {
            base_owned = std::env::current_dir().ok()?;
            base_owned.as_path()
        }
    };
    if engram_is_untrusted_link_target(base_path) || !base_path.is_absolute() {
        return None;
    }
    let base_steps = engram_local_path_steps(base_path)?;
    let mut combined = Vec::new();
    if matches!(path_steps.first(), Some(LocalPathStep::Root)) {
        // Drive-root-relative Windows path (`\foo\bar`): anchor to the trusted
        // base's disk prefix while discarding its subdirectories.
        if !cfg!(windows) {
            return None;
        }
        let Some(LocalPathStep::Prefix { raw, drive }) = base_steps.into_iter().next() else {
            return None;
        };
        combined.push(LocalPathStep::Prefix { raw, drive });
        combined.extend(path_steps);
    } else {
        if path_steps
            .iter()
            .any(|step| matches!(step, LocalPathStep::Root))
        {
            return None;
        }
        combined.extend(base_steps);
        combined.extend(path_steps);
    }
    Some(combined)
}

/// Joins `base` (when `path` is relative or drive-root-relative) and `path` by
/// component and collapses `.` and `..` lexically without touching the
/// filesystem, even when `base` carries a Windows verbatim `\\?\` prefix and
/// `path` uses forward slashes.
fn engram_lexical_join_steps(base: Option<&FsPath>, path: &FsPath) -> Option<PathBuf> {
    let combined = engram_anchor_local_steps(base, path)?;
    let mut lexical = PathBuf::new();
    for step in combined {
        match step {
            LocalPathStep::Prefix { raw, .. } => lexical = PathBuf::from(raw),
            LocalPathStep::Root => lexical.push(Component::RootDir),
            LocalPathStep::Cur => {}
            LocalPathStep::Parent => {
                lexical.pop();
            }
            LocalPathStep::Normal(segment) => lexical.push(segment),
        }
    }
    (!lexical.as_os_str().is_empty() && !engram_is_untrusted_link_target(&lexical))
        .then_some(lexical)
}

/// Guarded component-by-component local path walk for the linked-worktree
/// fallback. Windows drive prefixes are classified locally via `drive_is_local`
/// before any filesystem probe so mapped network drives fail closed without
/// touching remote servers. Name-surrogate reparse points (symlinks and Windows
/// mount points/junctions) are validated locally against network/device
/// prefixes and non-local drive letters with an `ENGRAM_LOCAL_LINK_MAX_HOPS`
/// cap before `canonicalize` runs; non-redirecting Windows reparse points (such
/// as OneDrive cloud placeholders) are treated as ordinary local entries via
/// `workspace_path_is_link_or_reparse`. Non-local destinations (network shares,
/// mapped network drives, devices) return `None`.
fn engram_walk_local_path_with(
    base: Option<&FsPath>,
    path: &FsPath,
    mode: LocalPathMode,
    mut drive_is_local: impl FnMut(u8) -> bool,
    mut inspect: impl FnMut(&FsPath) -> Option<bool>,
    mut read_link: impl FnMut(&FsPath) -> Option<PathBuf>,
    mut canonicalize: impl FnMut(&FsPath) -> Option<PathBuf>,
) -> Option<PathBuf> {
    let mut pending = VecDeque::from(engram_anchor_local_steps(base, path)?);
    let mut resolved = PathBuf::new();
    let mut existing_seen = false;
    let mut hops = 0usize;
    while let Some(step) = pending.pop_front() {
        match step {
            LocalPathStep::Prefix { raw, drive } => {
                if !drive_is_local(drive) {
                    return None;
                }
                resolved = PathBuf::from(raw);
            }
            LocalPathStep::Root => {
                resolved.push(Component::RootDir);
            }
            LocalPathStep::Cur => {}
            LocalPathStep::Parent => {
                resolved.pop();
            }
            LocalPathStep::Normal(segment) => {
                let candidate = resolved.join(&segment);
                let Some(is_link) = inspect(&candidate) else {
                    match mode {
                        LocalPathMode::RequireExisting { .. } => return None,
                        LocalPathMode::AllowMissingSuffix => {
                            if existing_seen {
                                let canonical = canonicalize(&resolved)?;
                                if engram_is_untrusted_link_target(&canonical)
                                    || !engram_path_drive_is_local(&canonical, &mut drive_is_local)
                                {
                                    return None;
                                }
                                resolved = canonical;
                            } else if !resolved.as_os_str().is_empty()
                                && let Some(canonical) = canonicalize(&resolved)
                            {
                                if engram_is_untrusted_link_target(&canonical)
                                    || !engram_path_drive_is_local(&canonical, &mut drive_is_local)
                                {
                                    return None;
                                }
                                resolved = canonical;
                            }
                            resolved.push(&segment);
                            while let Some(rest) = pending.pop_front() {
                                match rest {
                                    LocalPathStep::Parent => {
                                        resolved.pop();
                                    }
                                    LocalPathStep::Cur => {}
                                    LocalPathStep::Normal(part) => resolved.push(part),
                                    LocalPathStep::Prefix { .. } | LocalPathStep::Root => {
                                        return None;
                                    }
                                }
                            }
                            return (!resolved.as_os_str().is_empty()
                                && !engram_is_untrusted_link_target(&resolved)
                                && engram_path_drive_is_local(&resolved, &mut drive_is_local))
                            .then_some(resolved);
                        }
                    }
                };
                if is_link {
                    if let LocalPathMode::RequireExisting {
                        follow_final_link: false,
                    } = mode
                        && pending
                            .iter()
                            .all(|remaining| matches!(remaining, LocalPathStep::Cur))
                    {
                        return None;
                    }
                    hops += 1;
                    if hops > ENGRAM_LOCAL_LINK_MAX_HOPS {
                        return None;
                    }
                    let raw_target = read_link(&candidate)?;
                    if engram_is_untrusted_link_target(&raw_target) {
                        return None;
                    }
                    let target = engram_normalize_local_link_target(raw_target);
                    let target_steps = engram_local_path_steps(&target)?;
                    if target_steps.is_empty() {
                        return None;
                    }
                    match target_steps.first() {
                        Some(LocalPathStep::Prefix { .. }) => {
                            // Drive-relative link targets (`C:foo`) without a root are rejected.
                            if !matches!(target_steps.get(1), Some(LocalPathStep::Root)) {
                                return None;
                            }
                            resolved.clear();
                            existing_seen = false;
                        }
                        Some(LocalPathStep::Root) => {
                            if cfg!(windows) {
                                let prefix = match resolved.components().next() {
                                    Some(Component::Prefix(prefix)) => {
                                        PathBuf::from(prefix.as_os_str())
                                    }
                                    _ => return None,
                                };
                                resolved = prefix;
                            } else {
                                resolved.clear();
                            }
                            existing_seen = false;
                        }
                        _ => {}
                    }
                    for target_step in target_steps.into_iter().rev() {
                        pending.push_front(target_step);
                    }
                } else {
                    resolved = candidate;
                    existing_seen = true;
                }
            }
        }
    }

    if resolved.as_os_str().is_empty()
        || engram_is_untrusted_link_target(&resolved)
        || !engram_path_drive_is_local(&resolved, &mut drive_is_local)
    {
        return None;
    }
    let canonical = match mode {
        LocalPathMode::RequireExisting { .. } => canonicalize(&resolved)?,
        LocalPathMode::AllowMissingSuffix => {
            if existing_seen {
                canonicalize(&resolved)?
            } else {
                canonicalize(&resolved).unwrap_or(resolved)
            }
        }
    };
    (!engram_is_untrusted_link_target(&canonical)
        && engram_path_drive_is_local(&canonical, &mut drive_is_local))
    .then_some(canonical)
}

fn engram_guarded_local_path_with(
    base: Option<&FsPath>,
    path: &FsPath,
    mode: LocalPathMode,
    mut drive_is_local: impl FnMut(u8) -> bool,
    mut inspect: impl FnMut(&FsPath) -> Option<bool>,
    mut read_link: impl FnMut(&FsPath) -> Option<PathBuf>,
    mut canonicalize: impl FnMut(&FsPath) -> Option<PathBuf>,
) -> Option<PathBuf> {
    let physical = engram_walk_local_path_with(
        base,
        path,
        mode,
        &mut drive_is_local,
        &mut inspect,
        &mut read_link,
        &mut canonicalize,
    )?;
    let is_verbatim_path = matches!(
        path.components().next(),
        Some(Component::Prefix(prefix)) if prefix.kind().is_verbatim()
    );
    let has_parent = path
        .components()
        .any(|component| matches!(component, Component::ParentDir))
        || base.is_some_and(|base| {
            base.components()
                .any(|component| matches!(component, Component::ParentDir))
        });
    if cfg!(windows) && !is_verbatim_path && has_parent {
        let lexical_target = engram_lexical_join_steps(base, path)?;
        let lexical = engram_walk_local_path_with(
            None,
            &lexical_target,
            mode,
            &mut drive_is_local,
            &mut inspect,
            &mut read_link,
            &mut canonicalize,
        )?;
        if lexical != physical {
            return None;
        }
    }
    Some(physical)
}

/// Testable guarded local path resolver requiring an existing entry.
pub(crate) fn engram_resolve_local_path_with(
    base: Option<&FsPath>,
    path: &FsPath,
    follow_final_link: bool,
    drive_is_local: impl FnMut(u8) -> bool,
    inspect: impl FnMut(&FsPath) -> Option<bool>,
    read_link: impl FnMut(&FsPath) -> Option<PathBuf>,
    canonicalize: impl FnMut(&FsPath) -> Option<PathBuf>,
) -> Option<PathBuf> {
    engram_guarded_local_path_with(
        base,
        path,
        LocalPathMode::RequireExisting { follow_final_link },
        drive_is_local,
        inspect,
        read_link,
        canonicalize,
    )
}

/// Like [`engram_resolve_local_path_with`], but preserves trailing absent
/// path components (such as test selectors or globs) after canonicalizing the
/// validated link-free existing prefix. Any mapped network drive or
/// symlink/reparse component whose target names a network share, mapped drive,
/// or device is rejected before probing it or calling `canonicalize`. On
/// Windows, non-verbatim DOS paths with `..` are also checked under lexical
/// `..` collapse and rejected if the two interpretations disagree.
pub(crate) fn engram_canonical_local_path_with(
    base: Option<&FsPath>,
    path: &FsPath,
    drive_is_local: impl FnMut(u8) -> bool,
    inspect: impl FnMut(&FsPath) -> Option<bool>,
    read_link: impl FnMut(&FsPath) -> Option<PathBuf>,
    canonicalize: impl FnMut(&FsPath) -> Option<PathBuf>,
) -> Option<PathBuf> {
    engram_guarded_local_path_with(
        base,
        path,
        LocalPathMode::AllowMissingSuffix,
        drive_is_local,
        inspect,
        read_link,
        canonicalize,
    )
}

fn engram_resolve_local_path(
    base: Option<&FsPath>,
    path: &FsPath,
    follow_final_link: bool,
) -> Option<PathBuf> {
    engram_resolve_local_path_with(
        base,
        path,
        follow_final_link,
        engram_windows_drive_is_local,
        |candidate| {
            fs::symlink_metadata(candidate)
                .ok()
                .map(|metadata| workspace_path_is_link_or_reparse(candidate, &metadata))
        },
        |candidate| fs::read_link(candidate).ok(),
        |candidate| fs::canonicalize(candidate).ok(),
    )
}

fn engram_canonical_local_path(base: Option<&FsPath>, path: &FsPath) -> Option<PathBuf> {
    engram_canonical_local_path_with(
        base,
        path,
        engram_windows_drive_is_local,
        |candidate| {
            fs::symlink_metadata(candidate)
                .ok()
                .map(|metadata| workspace_path_is_link_or_reparse(candidate, &metadata))
        },
        |candidate| fs::read_link(candidate).ok(),
        |candidate| fs::canonicalize(candidate).ok(),
    )
}

fn engram_is_local_regular_dir(path: &FsPath) -> bool {
    fs::symlink_metadata(path).is_ok_and(|metadata| {
        !workspace_path_is_link_or_reparse(path, &metadata) && metadata.is_dir()
    })
}

fn engram_is_local_regular_file(path: &FsPath) -> bool {
    fs::symlink_metadata(path).is_ok_and(|metadata| {
        !workspace_path_is_link_or_reparse(path, &metadata) && metadata.is_file()
    })
}

fn engram_read_bounded_git_metadata(path: &FsPath) -> Option<String> {
    if !engram_is_local_regular_file(path) {
        return None;
    }
    let (bytes, metadata) =
        read_bounded_file_versioned(path, ENGRAM_GIT_METADATA_MAX_BYTES).ok()?;
    if workspace_path_is_link_or_reparse(path, &metadata) {
        return None;
    }
    String::from_utf8(bytes).ok()
}

fn engram_local_worktree_root(canonical_directory: &FsPath) -> Option<PathBuf> {
    canonical_directory
        .ancestors()
        .find(|ancestor| fs::symlink_metadata(ancestor.join(".git")).is_ok())
        .map(FsPath::to_path_buf)
}

/// Verifies all three linked-worktree admin invariants against `expected_common`:
/// 1. `own` sits directly under `<expected_common>/worktrees/<name>`,
/// 2. `own/commondir` is a readable non-link file (<= 4096 bytes) resolving
///    link-safely to `expected_common`, and
/// 3. `own/gitdir` is a readable non-link file (<= 4096 bytes) resolving
///    link-safely (with a non-link leaf) back to `canonical_dot_git`.
fn engram_linked_worktree_admin_valid(
    canonical_dot_git: &FsPath,
    own: &FsPath,
    expected_common: &FsPath,
) -> bool {
    let under_worktrees = own.parent().is_some_and(|parent| {
        parent.file_name().is_some_and(|name| name == "worktrees")
            && parent.parent() == Some(expected_common)
    });
    if !under_worktrees {
        return false;
    }
    let Some(commondir_file) = engram_resolve_local_path(None, &own.join("commondir"), false)
    else {
        return false;
    };
    let Some(raw_common) = engram_read_bounded_git_metadata(&commondir_file) else {
        return false;
    };
    let raw_common = raw_common.trim();
    if raw_common.is_empty() || engram_is_untrusted_link_target(FsPath::new(raw_common)) {
        return false;
    }
    let Some(canonical_common) =
        engram_resolve_local_path(Some(own), FsPath::new(raw_common), true)
    else {
        return false;
    };
    if canonical_common != expected_common || !engram_is_local_regular_dir(&canonical_common) {
        return false;
    }
    let Some(back_file) = engram_resolve_local_path(None, &own.join("gitdir"), false) else {
        return false;
    };
    let Some(back) = engram_read_bounded_git_metadata(&back_file) else {
        return false;
    };
    let raw_back = back.trim();
    if raw_back.is_empty() || engram_is_untrusted_link_target(FsPath::new(raw_back)) {
        return false;
    }
    engram_resolve_local_path(Some(own), FsPath::new(raw_back), false)
        .is_some_and(|canonical_back| canonical_back == canonical_dot_git)
}

/// Resolves the canonical local Git common directory of `root` without
/// following network links, symlinked metadata files, or unregistered linked
/// `.git` pointers. Linked worktrees require a readable matching `commondir`
/// and reciprocal `gitdir` backlink; real standalone separate-git-dir checkouts
/// (regular `HEAD`, no `commondir`, no `gitdir` backlink, not under another
/// repo's `worktrees/`) remain supported.
fn engram_local_git_common_dir(root: &FsPath) -> Option<PathBuf> {
    let canonical_start = engram_resolve_local_path(None, root, true)?;
    if !engram_is_local_regular_dir(&canonical_start) {
        return None;
    }
    for directory in canonical_start.ancestors() {
        let dot_git = directory.join(".git");
        match fs::symlink_metadata(&dot_git) {
            Ok(metadata) if workspace_path_is_link_or_reparse(&dot_git, &metadata) => return None,
            Ok(metadata) if metadata.is_dir() => {
                return engram_resolve_local_path(None, &dot_git, false);
            }
            Ok(metadata) if metadata.is_file() => {
                let canonical_dot_git = engram_resolve_local_path(None, &dot_git, false)?;
                let text = engram_read_bounded_git_metadata(&canonical_dot_git)?;
                let raw_gitdir = text.trim().strip_prefix("gitdir:")?.trim();
                if raw_gitdir.is_empty() || engram_is_untrusted_link_target(FsPath::new(raw_gitdir))
                {
                    return None;
                }
                let canonical_gitdir =
                    engram_resolve_local_path(Some(directory), FsPath::new(raw_gitdir), true)?;
                if !engram_is_local_regular_dir(&canonical_gitdir) {
                    return None;
                }
                let commondir_file = canonical_gitdir.join("commondir");
                match fs::symlink_metadata(&commondir_file) {
                    Ok(meta) if workspace_path_is_link_or_reparse(&commondir_file, &meta) => {
                        return None;
                    }
                    Ok(meta) if meta.is_file() => {
                        let raw_common = engram_read_bounded_git_metadata(&commondir_file)?;
                        let raw_common = raw_common.trim();
                        if raw_common.is_empty()
                            || engram_is_untrusted_link_target(FsPath::new(raw_common))
                        {
                            return None;
                        }
                        let canonical_common = engram_resolve_local_path(
                            Some(&canonical_gitdir),
                            FsPath::new(raw_common),
                            true,
                        )?;
                        if !engram_is_local_regular_dir(&canonical_common) {
                            return None;
                        }
                        return engram_linked_worktree_admin_valid(
                            &canonical_dot_git,
                            &canonical_gitdir,
                            &canonical_common,
                        )
                        .then_some(canonical_common);
                    }
                    Ok(_) => return None,
                    Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                        let has_head = engram_is_local_regular_file(&canonical_gitdir.join("HEAD"));
                        let has_no_gitdir_backlink = matches!(
                            fs::symlink_metadata(canonical_gitdir.join("gitdir")),
                            Err(back_err) if back_err.kind() == std::io::ErrorKind::NotFound
                        );
                        let under_other_worktrees =
                            canonical_gitdir.parent().is_some_and(|parent| {
                                parent.file_name().is_some_and(|name| name == "worktrees")
                                    && parent.parent().is_some_and(|common| {
                                        engram_is_local_regular_file(&common.join("HEAD"))
                                    })
                            });
                        return (has_head && has_no_gitdir_backlink && !under_other_worktrees)
                            .then_some(canonical_gitdir);
                    }
                    Err(_) => return None,
                }
            }
            Ok(_) => return None,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => return None,
        }
    }
    None
}

/// Verifies that `root` is either the main checkout of `expected_common` or a
/// genuine linked worktree registered under `<expected_common>/worktrees/<name>`
/// with a readable matching `commondir` and reciprocal `gitdir` backlink,
/// rejecting copied `.git` files, symlinks, oversized metadata, and network
/// Git indirection.
fn engram_linked_worktree_registered(root: &FsPath, expected_common: &FsPath) -> bool {
    let Some(canonical_root) = engram_resolve_local_path(None, root, true) else {
        return false;
    };
    let dot_git = canonical_root.join(".git");
    let Ok(metadata) = fs::symlink_metadata(&dot_git) else {
        return false;
    };
    if workspace_path_is_link_or_reparse(&dot_git, &metadata) {
        return false;
    }
    if metadata.is_dir() {
        return engram_resolve_local_path(None, &dot_git, false)
            .is_some_and(|canonical| canonical == expected_common);
    }
    if !metadata.is_file() {
        return false;
    }
    let Some(canonical_dot_git) = engram_resolve_local_path(None, &dot_git, false) else {
        return false;
    };
    let Some(text) = engram_read_bounded_git_metadata(&canonical_dot_git) else {
        return false;
    };
    let Some(raw_gitdir) = text.trim().strip_prefix("gitdir:").map(str::trim) else {
        return false;
    };
    if raw_gitdir.is_empty() || engram_is_untrusted_link_target(FsPath::new(raw_gitdir)) {
        return false;
    }
    let Some(own) = engram_resolve_local_path(Some(&canonical_root), FsPath::new(raw_gitdir), true)
    else {
        return false;
    };
    if !engram_is_local_regular_dir(&own) {
        return false;
    }
    engram_linked_worktree_admin_valid(&canonical_dot_git, &own, expected_common)
}

/// Whether the outer launcher argv of a `full` or `focused` invocation carries
/// one valid `--request-message-id <selector>` before `--`, gating the
/// linked-worktree observation fallback strictly to typed causal test requests
/// so ordinary local unbound linked-worktree launches never widen location or
/// credit observations.
fn engram_launcher_has_request_message_id(words: &[String]) -> bool {
    if !matches!(words.get(2).map(String::as_str), Some("full" | "focused")) {
        return false;
    }
    let mut index = 3usize;
    let mut seen_selector = false;
    while let Some(flag) = words.get(index).map(String::as_str) {
        if flag == "--" {
            break;
        }
        if flag == "--detach" {
            index += 1;
            continue;
        }
        if !matches!(
            flag,
            "--input"
                | "--notify"
                | "--item"
                | "--next-owner"
                | "--next-action"
                | "--require-binary-env"
                | "--request-message-id"
        ) {
            return false;
        }
        let Some(value) = words.get(index + 1).map(String::as_str) else {
            return false;
        };
        if flag == "--request-message-id" {
            if seen_selector || !mailbox_test_message_selector_valid(value) {
                return false;
            }
            seen_selector = true;
        }
        index += 2;
    }
    seen_selector
}

/// Resolves an explicit one-call `pushd` directory strictly through the
/// fallback's guarded local walker (never calling `engram_resolve_shell_move`),
/// rejecting network/device redirects and any climbing path whose logical
/// (lexical) and physical targets disagree.
pub(crate) fn engram_resolve_fallback_pushd_dir_with(
    directory: &str,
    mut resolve_local: impl FnMut(Option<&FsPath>, &FsPath) -> Option<PathBuf>,
    mut is_dir: impl FnMut(&FsPath) -> bool,
) -> Option<PathBuf> {
    let to = engram_msys_drive_path(directory);
    let to = FsPath::new(to.as_ref());
    if !to.is_absolute() || engram_is_untrusted_link_target(to) {
        return None;
    }
    let climbs = to
        .components()
        .any(|component| matches!(component, Component::ParentDir));
    let physical = resolve_local(None, to)?;
    if climbs {
        let lexical_target = engram_lexical_join_steps(None, to)?;
        if resolve_local(None, &lexical_target)? != physical {
            return None;
        }
    }
    is_dir(&physical).then_some(physical)
}

fn engram_resolve_fallback_pushd_dir(directory: &str) -> Option<PathBuf> {
    engram_resolve_fallback_pushd_dir_with(
        directory,
        |base, path| engram_resolve_local_path(base, path, true),
        engram_is_local_regular_dir,
    )
}

fn engram_fallback_same_root(candidate: &FsPath, actual_root: &FsPath) -> bool {
    #[cfg(unix)]
    {
        candidate == actual_root
    }
    #[cfg(not(unix))]
    {
        engram_exact_path_key(candidate) == engram_exact_path_key(actual_root)
    }
}

/// Interprets a script or argument path for the fallback's guarded local walk.
/// On Windows Bash readings (`bash_msys`), converts explicit MSYS drive
/// spellings (`/<drive>/...` -> `<DRIVE>:/...`) and refuses unmapped POSIX
/// absolute spellings (such as `/usr/...` or `/tmp/...`) whose MSYS mount
/// target differs from Windows drive-root-relative resolution. PowerShell and
/// cmd readings retain native Windows drive-root-relative handling.
fn engram_fallback_argument_path(
    value: &str,
    bash_msys: bool,
) -> Option<std::borrow::Cow<'_, str>> {
    if bash_msys && cfg!(windows) && value.starts_with('/') {
        if !engram_is_msys_drive_path(value) {
            return None;
        }
        return Some(engram_msys_drive_path(value));
    }
    Some(std::borrow::Cow::Borrowed(value))
}

/// Validates that the launcher script (`argv[1]`) resolves as a single path
/// whose derived launcher repository root (`dirname(dirname(script))` under
/// `<actual_root>/scripts/...`) matches `actual_root` exactly. On Windows Bash
/// readings (`bash_msys`), applies Git Bash's MSYS drive translation (`/c/...`
/// -> `C:/...`) and refuses unmapped POSIX absolute paths before the guarded
/// local walk.
fn engram_fallback_script_matches_root(
    script: &str,
    canonical_directory: &FsPath,
    actual_root: &FsPath,
    bash_msys: bool,
    resolve_arg_path: &impl Fn(Option<&FsPath>, &FsPath) -> Option<PathBuf>,
) -> bool {
    if script.is_empty()
        || script.starts_with('~')
        || script.contains(['$', '%', '!'])
        || engram_network_path(script)
    {
        return false;
    }
    let Some(script_path) = engram_fallback_argument_path(script, bash_msys) else {
        return false;
    };
    let Some(resolved_script) =
        resolve_arg_path(Some(canonical_directory), FsPath::new(script_path.as_ref()))
    else {
        return false;
    };
    let Some(scripts_dir) = resolved_script.parent() else {
        return false;
    };
    let Some(script_repo_root) = scripts_dir.parent() else {
        return false;
    };
    scripts_dir
        .file_name()
        .is_some_and(|name| name == "scripts")
        && engram_fallback_same_root(script_repo_root, actual_root)
}

/// Self-contained argument containment check for the linked-worktree
/// observation fallback: validates `argv[1]` (launcher script) as a single path
/// whose derived launcher root equals `actual_root`, validates single-path
/// `--manifest-path` values directly without whitespace/comma/`::` splitting,
/// and validates all remaining arguments against `actual_root` using the
/// guarded local path resolver.
fn engram_fallback_arguments_within(
    check: &EngramCheckCommand,
    actual_root: &FsPath,
    canonical_directory: &FsPath,
    resolve_arg_path: &impl Fn(Option<&FsPath>, &FsPath) -> Option<PathBuf>,
) -> bool {
    #[cfg(not(unix))]
    let root_key = engram_exact_path_key(actual_root);
    let line = engram_check_line(&check.normalized, check.simple);
    if !check.literal_pipe && engram_has_unquoted_expression(line) {
        return false;
    }
    let readings: Vec<(bool, Vec<String>)> = if check.literal_pipe {
        vec![(
            check.dialect == EngramShellDialect::Bash,
            check.argv.clone(),
        )]
    } else {
        match check.dialect {
            EngramShellDialect::Bash => {
                // Detached focused launches parsed by `engram_parse_focused_launch`
                // already scanned `line` with Bash rules and stripped validated
                // leading `CARGO_TARGET_DIR`/`TMPDIR`/`TMP`/`TEMP` assignments
                // from `check.argv`; reuse that validated boundary so `argv[1]`
                // stays the launcher script rather than shifting onto `node`.
                if engram_is_launch_only_focused_command(
                    &check.program,
                    check.argv.get(1..).unwrap_or(&[]),
                ) {
                    vec![(true, check.argv.clone())]
                } else {
                    let Some(words) = engram_shell_words_as(line, true) else {
                        return false;
                    };
                    vec![(true, words)]
                }
            }
            EngramShellDialect::PowerShell | EngramShellDialect::Cmd => {
                vec![(false, check.argv.clone())]
            }
            EngramShellDialect::Unknown => {
                let Some(words) = engram_shell_words_as(line, true) else {
                    return false;
                };
                vec![(false, check.argv.clone()), (true, words)]
            }
        }
    };
    let leads_out = |value: &str, bash_msys: bool| {
        value.starts_with('~')
            || value.contains(['$', '%', '!'])
            || engram_network_path(value)
            || (!value.is_empty() && {
                let Some(path_value) = engram_fallback_argument_path(value, bash_msys) else {
                    return true;
                };
                let Some(resolved) =
                    resolve_arg_path(Some(canonical_directory), FsPath::new(path_value.as_ref()))
                else {
                    return true;
                };
                #[cfg(unix)]
                {
                    !resolved.starts_with(actual_root)
                }
                #[cfg(not(unix))]
                {
                    !engram_path_within(&engram_exact_path_key(&resolved), &root_key)
                }
            })
    };
    let escapes = |value: &str, bash_msys: bool| {
        std::iter::once(value).chain(value.split(',')).any(|value| {
            leads_out(value, bash_msys)
                || value
                    .split_once("::")
                    .is_some_and(|(file, _)| leads_out(file, bash_msys))
        })
    };
    for (bash_msys, words) in &readings {
        let Some(script) = words.get(1) else {
            return false;
        };
        if !engram_fallback_script_matches_root(
            script,
            canonical_directory,
            actual_root,
            *bash_msys,
            resolve_arg_path,
        ) {
            return false;
        }
        let named_elsewhere = words.iter().enumerate().skip(2).any(|(index, word)| {
            if words[index - 1] == "--manifest-path" {
                return leads_out(word, *bash_msys);
            }
            if let Some(manifest) = word.strip_prefix("--manifest-path=") {
                return leads_out(manifest, *bash_msys);
            }
            engram_argument_values(word)
                .into_iter()
                .any(|value| escapes(value, *bash_msys))
        });
        if named_elsewhere {
            return false;
        }
    }
    true
}

/// Resolves the factual Git worktree root of a simple typed causal launcher
/// command (`--request-message-id`) running at the root of a registered linked
/// worktree of the session's configured local project when no matching local
/// claim or session-workdir root applies. Returns the canonical worktree path
/// only — this supplies factual observation placement, never a local Engram
/// verification target or credit.
pub(crate) fn engram_project_launcher_worktree(
    check: &EngramCheckCommand,
    workdir: &FsPath,
    project_root: Option<&FsPath>,
    directories: Option<&[Option<String>]>,
) -> Option<PathBuf> {
    engram_project_launcher_worktree_with_arg_path(
        check,
        workdir,
        project_root,
        directories,
        engram_canonical_local_path,
    )
}

/// Testable seam for [`engram_project_launcher_worktree`] with an injectable
/// guarded argument path resolver.
pub(crate) fn engram_project_launcher_worktree_with_arg_path(
    check: &EngramCheckCommand,
    workdir: &FsPath,
    project_root: Option<&FsPath>,
    directories: Option<&[Option<String>]>,
    resolve_arg_path: impl Fn(Option<&FsPath>, &FsPath) -> Option<PathBuf>,
) -> Option<PathBuf> {
    let launcher_words = check
        .simple
        .then(|| EngramHost::launcher_arguments(check))
        .flatten()?;
    if !engram_launcher_has_request_message_id(&launcher_words) {
        return None;
    }
    let project_root = project_root?;
    if engram_is_untrusted_link_target(project_root) || engram_is_untrusted_link_target(workdir) {
        return None;
    }
    let expected_common = engram_local_git_common_dir(project_root)?;
    let validate_canonical_dir = |canonical_directory: PathBuf| -> Option<PathBuf> {
        if !engram_is_local_regular_dir(&canonical_directory) {
            return None;
        }
        let actual_root = engram_local_worktree_root(&canonical_directory)?;
        if canonical_directory != actual_root
            || !engram_linked_worktree_registered(&actual_root, &expected_common)
        {
            return None;
        }
        engram_fallback_arguments_within(
            check,
            &actual_root,
            &canonical_directory,
            &resolve_arg_path,
        )
        .then_some(actual_root)
    };
    if let Some(directory) = check.directory.as_deref() {
        let canonical_directory = engram_resolve_fallback_pushd_dir(directory)?;
        return validate_canonical_dir(canonical_directory);
    }
    let mut resolved: Option<PathBuf> = None;
    for directory in directories? {
        let canonical_directory = match directory.as_deref() {
            Some(cwd) => {
                if cfg!(windows) && cwd.starts_with('/') && !engram_is_msys_drive_path(cwd) {
                    return None;
                }
                let cwd = engram_msys_drive_path(cwd);
                engram_resolve_local_path(Some(workdir), FsPath::new(cwd.as_ref()), true)?
            }
            None => engram_resolve_local_path(None, workdir, true)?,
        };
        let next = validate_canonical_dir(canonical_directory)?;
        if let Some(prior) = &resolved
            && *prior != next
        {
            return None;
        }
        resolved = Some(next);
    }
    resolved
}
