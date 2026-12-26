/// Result of a confirmed teardown.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Destroyed {
    Removed,
    Absent,
}
