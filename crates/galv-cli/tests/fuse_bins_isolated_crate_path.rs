mod common;

use crate::common::galv_bin;

/// Intentionally uses `use crate::common::...` so dogfooding `galv test --fuse-bins`
/// on Galvanize itself exercises real auto-isolation alongside fused sibling tests.
#[test]
fn crate_root_path_target_runs_cleanly_in_isolation() {
    assert!(galv_bin().is_file());
}
