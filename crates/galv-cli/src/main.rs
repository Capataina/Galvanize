mod cli_app;

fn main() {
    cli_app::run();
}

#[cfg(test)]
mod tests {
    use std::ffi::OsString;

    use crate::cli_app::normalize_cli_args;

    fn norm(args: &[&str]) -> Vec<String> {
        normalize_cli_args(args.iter().map(OsString::from))
            .into_iter()
            .map(|s| s.to_string_lossy().into_owned())
            .collect()
    }

    #[test]
    fn strips_injected_galv_arg_for_cargo_subcommand_invocation() {
        assert_eq!(
            norm(&["/usr/local/bin/cargo-galv", "galv", "test", "--stream"]),
            vec!["/usr/local/bin/cargo-galv", "test", "--stream"]
        );
        assert_eq!(
            norm(&["C:\\bin\\cargo-galv.exe", "galv", "passes"]),
            vec!["C:\\bin\\cargo-galv.exe", "passes"]
        );
    }

    #[test]
    fn preserves_direct_galv_and_direct_cargo_galv_args() {
        assert_eq!(
            norm(&["/usr/local/bin/galv", "test", "--fuse-bins"]),
            vec!["/usr/local/bin/galv", "test", "--fuse-bins"]
        );
        assert_eq!(
            norm(&["cargo-galv", "test", "galv"]),
            vec!["cargo-galv", "test", "galv"]
        );
    }
}
