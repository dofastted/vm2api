Each extension crate lives in a direct subdirectory with its own `Cargo.toml`.
Declare its directory name in `rust_crates` in the corresponding surface contract.
Keep this file so the workspace glob has a match even with zero extension crates.
