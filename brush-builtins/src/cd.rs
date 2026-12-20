use std::io::Write;
use std::path::PathBuf;

use brush_core::{ExecutionResult, builtins, error};

/// Change the current shell working directory.
#[derive(winnow_args::Args)]
#[arg(disable_help_short, disable_version_flag, disable_help_subcommand)]
pub(crate) struct CdCommand {
    /// Force following symlinks.
    #[arg(short = 'L', overrides = "-P")]
    force_follow_symlinks: bool,

    /// Use physical dir structure without following symlinks.
    #[arg(short = 'P', overrides = "-L")]
    use_physical_dir: bool,

    /// Exit with non zero exit status if current working directory resolution fails.
    #[arg(short = 'e')]
    exit_on_failed_cwd_resolution: bool,

    /// Show file with extended attributes as a dir with extended
    /// attributes.
    #[arg(short = '@')]
    file_with_xattr_as_dir: bool,

    /// By default it is the value of the HOME shell variable. If `TARGET_DIR` is "-", it is
    /// converted to $OLDPWD.
    #[arg(positional)]
    target_dirs: Vec<PathBuf>,
}

brush_winnow_args_adapter::impl_parse_args!(CdCommand);

impl<SE: brush_core::ShellExtensions> builtins::Builtin<SE> for CdCommand {
    type Error = brush_core::Error;

    async fn execute(
        self,
        context: brush_core::ExecutionContext<'_, SE>,
    ) -> Result<ExecutionResult, Self::Error> {
        // TODO(cd): implement 'cd -@'
        if self.file_with_xattr_as_dir {
            return error::unimp("cd -@");
        }

        if self.target_dirs.len() > 1 {
            writeln!(
                context.stderr(),
                "{}{}: too many arguments",
                context.error_prolog(),
                context.command_name
            )?;
            return Ok(ExecutionResult::new(2));
        }

        let mut should_print = false;
        let mut target_dir = if let Some(target_dir) = self.target_dirs.first() {
            // `cd -', equivalent to `cd $OLDPWD'
            if target_dir.as_os_str() == "-" {
                should_print = true;
                if let Some(oldpwd) = context.shell.env_str("OLDPWD") {
                    PathBuf::from(oldpwd.to_string())
                } else {
                    writeln!(context.stderr(), "{}OLDPWD not set", context.error_prolog())?;
                    return Ok(ExecutionResult::general_error());
                }
            } else if target_dir.as_os_str().is_empty() {
                writeln!(
                    context.stderr(),
                    "{}{}: null directory",
                    context.error_prolog(),
                    context.command_name
                )?;
                return Ok(ExecutionResult::general_error());
            } else if let Some(found) = find_in_cdpath(&context, target_dir) {
                should_print = true;
                found
            } else {
                // TODO(cd): remove clone, and use temporary lifetime extension after rust 1.75
                target_dir.clone()
            }
        // `cd' without arguments is equivalent to `cd $HOME'
        } else {
            if let Some(home_var) = context.shell.env_str("HOME") {
                PathBuf::from(home_var.to_string())
            } else {
                writeln!(
                    context.stderr(),
                    "{}{}: HOME not set",
                    context.error_prolog(),
                    context.command_name
                )?;
                return Ok(ExecutionResult::general_error());
            }
        };

        if self.use_physical_dir
            || context
                .shell
                .options()
                .do_not_resolve_symlinks_when_changing_dir
        {
            // -e is only relevant in physical mode.
            if self.exit_on_failed_cwd_resolution {
                return error::unimp("cd -e");
            }

            let given = context.shell.absolute_path(target_dir);
            // A directory behind a link into another mount namespace has no path of its
            // own here: the link's text names a different directory, or none.
            target_dir = match given.canonicalize() {
                Ok(physical) if same_directory(&physical, &given) => physical,
                Ok(_) => given,
                Err(_) if given.is_dir() => given,
                Err(err) => return Err(err.into()),
            };
        }

        context.shell.set_working_dir(&target_dir)?;

        // Bash compatibility
        // https://www.gnu.org/software/bash/manual/bash.html#index-cd
        // If a non-empty directory name from CDPATH is used, or if '-' is the first argument, and
        // the directory change is successful, the absolute pathname of the new working
        // directory is written to the standard output.
        if should_print {
            writeln!(
                context.stdout(),
                "{}",
                context.shell.working_dir().display()
            )?;
        }

        Ok(ExecutionResult::success())
    }
}

/// Returns the directory that `CDPATH` gives for a relative `target`, if a named directory
/// of `CDPATH` holds it. As in bash, `cd` then prints the directory it changed to.
fn find_in_cdpath(
    context: &brush_core::ExecutionContext<'_, impl brush_core::ShellExtensions>,
    target: &std::path::Path,
) -> Option<PathBuf> {
    let first = target.components().next()?;
    if target.is_absolute()
        || matches!(
            first,
            std::path::Component::CurDir | std::path::Component::ParentDir
        )
    {
        return None;
    }
    let cdpath = context.shell.env_str("CDPATH")?;
    for dir in cdpath.split(':') {
        // An empty entry is the working directory, which `cd` uses without `CDPATH`: it
        // prints nothing for it.
        let candidate = if dir.is_empty() {
            target.to_path_buf()
        } else {
            std::path::Path::new(dir).join(target)
        };
        if context.shell.absolute_path(&candidate).is_dir() {
            return (!dir.is_empty()).then_some(candidate);
        }
    }
    None
}

#[cfg(unix)]
pub(crate) fn same_directory(a: &std::path::Path, b: &std::path::Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    match (std::fs::metadata(a), std::fs::metadata(b)) {
        (Ok(a), Ok(b)) => a.dev() == b.dev() && a.ino() == b.ino(),
        _ => false,
    }
}

#[cfg(not(unix))]
pub(crate) fn same_directory(_: &std::path::Path, _: &std::path::Path) -> bool {
    true
}
