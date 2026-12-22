//! Filesystem interaction in the shell.

use std::path::{Path, PathBuf};

use crate::{
    ExecutionParameters, ShellFd,
    env::{EnvironmentLookup, EnvironmentScope},
    error, openfiles, pathsearch,
    sys::users,
    variables,
};

impl<SE: crate::extensions::ShellExtensions> crate::Shell<SE> {
    /// Sets the shell's current working directory to the given path.
    ///
    /// # Arguments
    ///
    /// * `target_dir` - The path to set as the working directory.
    pub fn set_working_dir(&mut self, target_dir: impl AsRef<Path>) -> Result<(), error::Error> {
        let target = target_dir.as_ref();
        let abs_path = if target.is_relative() && !self.working_dir().is_dir() {
            let as_text = path_from_missing_directory(self.working_dir(), target);
            // The directory itself may still be there, under another name.
            let from_handle = || self.reachable_working_dir().join(target).canonicalize();
            if as_text.is_dir() {
                as_text
            } else {
                from_handle().unwrap_or(as_text)
            }
        } else {
            self.absolute_path(target)
        };

        // As `cd -L` in bash: read `..` as text first, so that `link/..` is the folder the
        // link is in. If that names no directory, let the system read the path, where
        // `link/..` is the parent of the folder the link leads to, and take that directory
        // by its real path. Keeping the text there would leave the shell in a directory
        // that does not exist.
        let logical = logical_path_of(&abs_path);
        let logical_metadata = logical.as_deref().map(std::fs::metadata);
        let (cleaned_path, metadata) = match (logical, logical_metadata) {
            (Some(logical), Some(Ok(m))) if m.is_dir() => (logical, Ok(m)),
            (Some(logical), Some(other)) if logical == abs_path => (logical, other),
            _ => {
                let metadata = std::fs::metadata(&abs_path);
                (physical_path_of(&abs_path), metadata)
            }
        };

        match metadata {
            Ok(m) => {
                if !m.is_dir() {
                    return Err(error::ErrorKind::NotADirectory(abs_path).into());
                }
            }
            Err(e) => {
                // Name the directory as the caller gave it, so the message says what was missing.
                let text = e.to_string();
                let reason = text.split(" (os error ").next().unwrap_or(&text);
                return Err(std::io::Error::new(
                    e.kind(),
                    format!("{}: {reason}", target_dir.as_ref().display()),
                )
                .into());
            }
        }

        // The shell keeps its directory as a path, so nothing else refuses one that the
        // user may not search, as `chdir` would.
        #[cfg(unix)]
        if nix::unistd::access(&cleaned_path, nix::unistd::AccessFlags::X_OK).is_err() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                format!("{}: Permission denied", target_dir.as_ref().display()),
            )
            .into());
        }

        let pwd = cleaned_path.to_string_lossy().to_string();

        self.env.update_or_add(
            "PWD",
            variables::ShellValueLiteral::Scalar(pwd),
            |_| Ok(()),
            EnvironmentLookup::Anywhere,
            EnvironmentScope::Global,
        )?;
        let oldpwd = self.replace_working_dir(cleaned_path);

        self.env.update_or_add(
            "OLDPWD",
            variables::ShellValueLiteral::Scalar(oldpwd.to_string_lossy().to_string()),
            |_| Ok(()),
            EnvironmentLookup::Anywhere,
            EnvironmentScope::Global,
        )?;

        Ok(())
    }

    /// Sets the path of the shell's current working directory, a directory, and holds it open.
    /// Returns the path before.
    pub(crate) fn replace_working_dir(&mut self, path: PathBuf) -> PathBuf {
        self.working_dir_handle = open_directory(&path);
        std::mem::replace(&mut self.working_dir, path)
    }

    /// Returns a path that leads to the shell's current working directory now: its own path
    /// while that names a directory; once the directory was renamed, its new path; and once it
    /// was removed, the one the shell holds open. As in bash, programs start there. Otherwise,
    /// as when no path to it may be walked, the shell's own path: the use of that then fails.
    pub(crate) fn reachable_working_dir(&self) -> std::borrow::Cow<'_, Path> {
        #[cfg(target_os = "linux")]
        if let Some(handle) = &self.working_dir_handle
            && !self.working_dir.is_dir()
        {
            use std::os::{fd::AsRawFd, unix::fs::MetadataExt};
            let held = PathBuf::from(format!("/proc/self/fd/{}", handle.as_raw_fd()));
            if handle.metadata().is_ok_and(|meta| meta.nlink() == 0) {
                return held.into();
            }
            if let Ok(path) = held.canonicalize() {
                return path.into();
            }
        }
        self.working_dir.as_path().into()
    }

    /// Tilde-shortens the given string, replacing the user's home directory with a tilde.
    ///
    /// # Arguments
    ///
    /// * `s` - The string to shorten.
    pub fn tilde_shorten(&self, s: String) -> String {
        if let Some(home_dir) = self.home_dir()
            && let Some(stripped) = s.strip_prefix(home_dir.to_string_lossy().as_ref())
            // Home must match whole path components: /home/user is not a prefix of /home/users.
            && (stripped.is_empty() || stripped.starts_with(std::path::is_separator))
        {
            return format!("~{stripped}");
        }
        s
    }

    /// Returns the shell's current home directory, if available.
    pub(crate) fn home_dir(&self) -> Option<PathBuf> {
        if let Some(home) = self.env.get_str("HOME", self) {
            Some(PathBuf::from(home.to_string()))
        } else {
            // HOME isn't set, so let's sort it out ourselves.
            users::get_current_user_home_dir()
        }
    }

    /// Finds executables with the given name in the shell's current PATH, yielding each match
    /// in search order.
    ///
    /// # Arguments
    ///
    /// * `filename` - The name of the executable to look for.
    pub fn find_executables_in_path<'a>(
        &'a self,
        filename: &'a str,
    ) -> impl Iterator<Item = PathBuf> + 'a {
        let path_var = self.env.get_str("PATH", self).unwrap_or_default();
        let paths = crate::sys::fs::split_paths(path_var.as_ref());

        pathsearch::search_for_executable(paths, filename)
    }

    /// Finds executables in the shell's current default PATH, with filenames matching the
    /// given prefix.
    ///
    /// # Arguments
    ///
    /// * `filename_prefix` - The prefix to match against executable filenames.
    pub fn find_executables_in_path_with_prefix(
        &self,
        filename_prefix: &str,
        case_insensitive: bool,
    ) -> impl Iterator<Item = PathBuf> {
        let path_var = self.env.get_str("PATH", self).unwrap_or_default();
        let paths = crate::sys::fs::split_paths(path_var.as_ref());

        pathsearch::search_for_executable_with_prefix(paths, filename_prefix, case_insensitive)
    }

    /// Determines whether the given filename is the name of an executable in one of the
    /// directories in the shell's current PATH. If found, returns the path.
    ///
    /// # Arguments
    ///
    /// * `candidate_name` - The name of the file to look for.
    pub fn find_first_executable_in_path<S: AsRef<str>>(
        &self,
        candidate_name: S,
    ) -> Option<PathBuf> {
        self.find_executables_in_path(candidate_name.as_ref())
            .next()
    }

    /// Uses the shell's hash-based path cache to check whether the given filename is the name
    /// of an executable in one of the directories in the shell's current PATH. If found,
    /// ensures the path is in the cache and returns it.
    ///
    /// # Arguments
    ///
    /// * `candidate_name` - The name of the file to look for.
    pub fn find_first_executable_in_path_using_cache<S: AsRef<str>>(
        &mut self,
        candidate_name: S,
    ) -> Option<PathBuf>
    where
        String: From<S>,
    {
        if let Some(cached_path) = self.program_location_cache.get(&candidate_name) {
            Some(cached_path)
        } else if let Some(found_path) = self.find_first_executable_in_path(&candidate_name) {
            self.program_location_cache
                .set(candidate_name, found_path.clone());
            Some(found_path)
        } else {
            None
        }
    }

    /// Resolves a command name by searching the shell's current PATH.
    ///
    /// Unlike [`Self::find_first_executable_in_path`], a non-executable entry in the PATH
    /// resolves as the command; the shell reports it as the command and then fails to run it.
    /// See [`pathsearch::resolve_command`].
    ///
    /// # Arguments
    ///
    /// * `candidate_name` - The name of the command to resolve.
    pub fn resolve_command_in_path<S: AsRef<str>>(&self, candidate_name: S) -> Option<PathBuf> {
        let path_var = self.env.get_str("PATH", self).unwrap_or_default();
        let cwd = self.working_dir();
        let resolved_paths: Vec<PathBuf> = crate::sys::fs::split_paths(path_var.as_ref())
            .map(|p| {
                if p.as_os_str().is_empty() {
                    cwd.to_path_buf()
                } else if p.is_relative() {
                    cwd.join(p)
                } else {
                    p
                }
            })
            .collect();
        pathsearch::resolve_command(
            resolved_paths.iter().map(PathBuf::as_path),
            candidate_name.as_ref(),
        )
    }

    /// Like [`Self::resolve_command_in_path`], but consults the shell's hash-based path cache
    /// first and caches whatever a search turns up.
    ///
    /// # Arguments
    ///
    /// * `candidate_name` - The name of the command to resolve.
    pub fn resolve_command_in_path_using_cache<S: AsRef<str>>(
        &mut self,
        candidate_name: S,
    ) -> Option<PathBuf>
    where
        String: From<S>,
    {
        if let Some(cached_path) = self.program_location_cache.get(&candidate_name) {
            return Some(cached_path);
        }

        let found_path = self.resolve_command_in_path(candidate_name.as_ref())?;
        self.program_location_cache
            .set(candidate_name, found_path.clone());

        Some(found_path)
    }

    /// Resolves the name of an external command to the program to run, as running
    /// the command would: a name with a path separator is a path, relative to the
    /// working directory; any other is looked up in `PATH`, as
    /// [`Self::resolve_command_in_path_using_cache`] does.
    ///
    /// # Arguments
    ///
    /// * `name` - The name of the command.
    pub fn resolve_external_command(&mut self, name: &str) -> Option<PathBuf> {
        if crate::sys::fs::contains_path_separator(name) {
            Some(crate::sys::fs::resolve_executable_path(
                PathBuf::from(name),
                self.working_dir(),
            ))
        } else {
            self.resolve_command_in_path_using_cache(name)
        }
    }

    /// Gets the absolute form of the given path.
    ///
    /// # Arguments
    ///
    /// * `path` - The path to get the absolute form of.
    pub fn absolute_path(&self, path: impl AsRef<Path>) -> PathBuf {
        let path = path.as_ref();
        if path.as_os_str().is_empty() || path.is_absolute() {
            path.to_owned()
        } else {
            self.working_dir().join(path)
        }
    }

    /// Opens the given file, using the context of this shell and the provided execution parameters.
    ///
    /// # Arguments
    ///
    /// * `options` - The options to use opening the file.
    /// * `path` - The path to the file to open; may be relative to the shell's working directory.
    /// * `params` - Execution parameters.
    pub(crate) fn open_file(
        &self,
        options: &std::fs::OpenOptions,
        path: impl AsRef<Path>,
        params: &ExecutionParameters,
    ) -> Result<openfiles::OpenFile, std::io::Error> {
        if let Some(guard) = self.execution_guard() {
            let file = guard
                .open_redirect(
                    &self.reachable_working_dir(),
                    path.as_ref(),
                    crate::guard::GuardRedirectMode::Read,
                    0,
                    self.depth() as u32,
                    self.nested_eval_depth() > 0,
                )
                .map_err(|err| match err {
                    crate::guard::GuardError::Io(io_err) => io_err,
                    crate::guard::GuardError::DenyCommand(msg)
                    | crate::guard::GuardError::DenyAbort(msg) => {
                        std::io::Error::new(std::io::ErrorKind::PermissionDenied, msg)
                    }
                })?;
            return Ok(file.into());
        }

        // Give platform-specific code a chance to handle special files
        // (e.g. /dev/null on Windows, which needs to open NUL instead).
        // This is checked before absolute_path so that paths like /dev/null
        // are intercepted on platforms where they aren't valid native paths.
        if let Some(result) = crate::sys::fs::try_open_special_open_file(path.as_ref()) {
            return result;
        }

        let path = path.as_ref();
        let path_to_open = if path.is_relative() && !path.as_os_str().is_empty() {
            self.reachable_working_dir().join(path)
        } else {
            path.to_owned()
        };

        // See if this is a reference to a file descriptor. These paths should
        // reflect the shell's current execution fds, which can differ from the
        // host process fds after redirections like here-docs.
        if let Some(fd_num) = shell_fd_path_to_fd(&path_to_open)
            && let Some(open_file) = params.try_fd(self, fd_num)
        {
            return Ok(open_file);
        }

        Ok(options.open(path_to_open)?.into())
    }

    /// Opens a redirection target through the ashen execution guard when active.
    pub(crate) fn open_redirect_file(
        &self,
        options: &std::fs::OpenOptions,
        path: impl AsRef<Path>,
        mode: crate::guard::GuardRedirectMode,
        fd: ShellFd,
        params: &ExecutionParameters,
    ) -> Result<openfiles::OpenFile, error::Error> {
        if let Some(guard) = self.execution_guard() {
            let path_ref = path.as_ref();
            let abs = self.absolute_path(path_ref);
            // Map shell-virtual /dev/stdin, /dev/stdout, /dev/stderr and non-reserved
            // shell FDs (like process substitution pipes at fd 63) ONLY AFTER
            // authorizing the Redirect action through the reference monitor (PR-01).
            if let Some(fd_num) = shell_fd_path_to_fd(&abs) {
                if guard.is_reserved_fd(fd_num) {
                    return Err(error::ErrorKind::PolicyDenied(format!(
                        "access to reserved control fd {fd_num} is forbidden"
                    ))
                    .into());
                }
                if let Some(open_file) = params.try_fd(self, fd_num) {
                    let rewritten = guard
                        .authorize_virtual_redirect(
                            self.working_dir(),
                            &abs,
                            mode,
                            fd,
                            self.depth() as u32,
                            self.nested_eval_depth() > 0,
                        )
                        .map_err(error::Error::from)?;
                    if let Some(file) = rewritten {
                        return Ok(file.into());
                    }
                    return Ok(open_file);
                }
            }
            let file = guard
                .open_redirect(
                    &self.reachable_working_dir(),
                    path_ref,
                    mode,
                    fd,
                    self.depth() as u32,
                    self.nested_eval_depth() > 0,
                )
                .map_err(error::Error::from)?;
            return Ok(file.into());
        }

        self.open_file(options, path.as_ref(), params)
            .map_err(|err| {
                error::ErrorKind::RedirectionFailure(
                    path.as_ref().to_string_lossy().to_string(),
                    err.to_string(),
                )
                .into()
            })
    }

    /// Opens a `source`/`.` script file through the ashen execution guard when active.
    pub(crate) fn open_source_file(
        &self,
        path: impl AsRef<Path>,
        params: &ExecutionParameters,
    ) -> Result<openfiles::OpenFile, error::Error> {
        if let Some(guard) = self.execution_guard() {
            let path_ref = path.as_ref();
            let abs = self.absolute_path(path_ref);
            if let Some(fd_num) = shell_fd_path_to_fd(&abs) {
                if guard.is_reserved_fd(fd_num) {
                    return Err(error::ErrorKind::PolicyDenied(format!(
                        "access to reserved control fd {fd_num} is forbidden"
                    ))
                    .into());
                }
                if let Some(open_file) = params.try_fd(self, fd_num) {
                    guard
                        .authorize_virtual_source(
                            self.working_dir(),
                            &abs,
                            self.depth() as u32,
                            self.nested_eval_depth() > 0,
                        )
                        .map_err(error::Error::from)?;
                    return Ok(open_file);
                }
            }
            let file = guard
                .open_source_file(
                    &self.reachable_working_dir(),
                    path_ref,
                    self.depth() as u32,
                    self.nested_eval_depth() > 0,
                )
                .map_err(error::Error::from)?;
            return Ok(file.into());
        }

        let mut options = std::fs::File::options();
        options.read(true);
        self.open_file(&options, path.as_ref(), params)
            .map_err(|e| error::ErrorKind::FailedSourcingFile(path.as_ref().to_owned(), e).into())
    }

    /// Replaces the shell's currently configured open files with the given set.
    /// Typically only used by exec-like builtins.
    ///
    /// # Arguments
    ///
    /// * `open_files` - The new set of open files to use.
    pub fn replace_open_files(
        &mut self,
        open_fds: impl Iterator<Item = (ShellFd, openfiles::OpenFile)>,
    ) {
        self.open_files = openfiles::OpenFiles::from(open_fds);
    }

    pub(crate) const fn persistent_open_files(&self) -> &openfiles::OpenFiles {
        &self.open_files
    }
}

/// Opens the given directory for no more than to reach it later, if the platform can.
#[cfg_attr(
    not(target_os = "linux"),
    allow(clippy::missing_const_for_fn, reason = "opens on Linux only")
)]
pub(super) fn open_directory(path: &Path) -> Option<std::sync::Arc<std::fs::File>> {
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::fs::OpenOptionsExt;
        let flags = nix::fcntl::OFlag::O_PATH | nix::fcntl::OFlag::O_DIRECTORY;
        std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(flags.bits())
            .open(path)
            .ok()
            .map(std::sync::Arc::new)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = path;
        None
    }
}

/// The path that `target` names from `dir`, a directory that is gone: as in bash, each leading
/// `..` drops a component of `dir` as text, as no directory is there to ask for its parent.
fn path_from_missing_directory(dir: &Path, target: &Path) -> PathBuf {
    use std::path::Component;
    let mut base = dir.to_path_buf();
    let mut rest = target.components();
    loop {
        let ahead = rest.clone();
        match rest.next() {
            Some(Component::ParentDir) => {
                base.pop();
            }
            Some(Component::CurDir) => {}
            _ => return base.join(ahead.as_path()),
        }
    }
}

fn shell_fd_path_to_fd(path: &Path) -> Option<ShellFd> {
    match path.to_str()? {
        "/dev/stdin" => return Some(openfiles::OpenFiles::STDIN_FD),
        "/dev/stdout" => return Some(openfiles::OpenFiles::STDOUT_FD),
        "/dev/stderr" => return Some(openfiles::OpenFiles::STDERR_FD),
        _ => {}
    }

    // The shell's own descriptors, also as `/proc` names them: the process's may differ.
    let own_pid_fds = std::format!("/proc/{}/fd", std::process::id());
    let fd_dirs = [
        "/dev/fd",
        "/proc/self/fd",
        "/proc/thread-self/fd",
        own_pid_fds.as_str(),
    ];
    if let Some(parent) = path.parent()
        && fd_dirs.iter().any(|dir| parent == Path::new(dir))
        && let Some(filename) = path.file_name()
    {
        filename.to_string_lossy().parse::<ShellFd>().ok()
    } else {
        None
    }
}

/// `path` with each `..` taken as text, as `cd -L` reads it: the component before it goes,
/// whatever a link there leads to. `None` when a `..` steps out of something that is not a
/// directory, which bash checks before it drops the component: `dir/missing/..` is not `dir`.
fn logical_path_of(path: &Path) -> Option<PathBuf> {
    let mut logical = PathBuf::new();
    for component in path.components() {
        match component {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                if !logical.is_dir() {
                    return None;
                }
                logical.pop();
            }
            other => logical.push(other),
        }
    }
    Some(logical)
}

/// The real path of the directory at `path`, or `path` as it stands when the system gives no
/// path that leads to the same directory, as for one behind a link into another mount
/// namespace.
fn physical_path_of(path: &Path) -> PathBuf {
    use crate::sys::fs::PathExt as _;

    match path.canonicalize() {
        Ok(physical)
            if physical
                .get_device_and_inode()
                .ok()
                .zip(path.get_device_and_inode().ok())
                .is_some_and(|(found, given)| found == given) =>
        {
            physical
        }
        _ => path.to_owned(),
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn leading_dot_dot_is_text_when_the_directory_is_gone() {
        let from =
            |target: &str| path_from_missing_directory(Path::new("/x/gone"), Path::new(target));
        assert_eq!(from(".."), Path::new("/x"));
        assert_eq!(from("./../../y"), Path::new("/y"));
        assert_eq!(from("../gone"), Path::new("/x/gone"));
        assert_eq!(from("sub/.."), Path::new("/x/gone/sub/.."));
    }

    /// `..` drops the component before it as text, link or not, but only when that component
    /// is a directory; and a directory reached through a link has its real path.
    #[test]
    fn dot_dot_is_text_after_a_directory_and_nothing_after_anything_else() -> anyhow::Result<()> {
        let root = tempfile::tempdir()?;
        let root = root.path().canonicalize()?;
        std::fs::create_dir_all(root.join("plain"))?;
        std::fs::create_dir_all(root.join("nest"))?;
        std::os::unix::fs::symlink("../plain", root.join("nest/in"))?;
        std::fs::write(root.join("nest/file"), "")?;

        assert_eq!(
            logical_path_of(&root.join("nest/in/../x")),
            Some(root.join("nest/x"))
        );
        assert_eq!(
            logical_path_of(&root.join("nest/./in/")),
            Some(root.join("nest/in"))
        );
        assert_eq!(logical_path_of(&root.join("nest/missing/..")), None);
        assert_eq!(logical_path_of(&root.join("nest/file/..")), None);

        assert_eq!(physical_path_of(&root.join("nest/in/..")), root);
        assert_eq!(physical_path_of(&root.join("nest/in")), root.join("plain"));
        Ok(())
    }
}
