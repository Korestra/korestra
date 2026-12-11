// SPDX-License-Identifier: Apache-2.0
//! The lock that keeps one project's distillation to one pass at a time.

use uuid::Uuid;

/// The advisory-lock key of a project's distillation pass. One lock serializes
/// the project agent, the Review button and `korestra distill`, across
/// processes.
pub fn project_lock_key(project: Uuid) -> (i32, i32) {
    let b = project.as_bytes();
    // A fixed class slot keeps these apart from any other advisory lock.
    (0x0050_4D48, i32::from_be_bytes([b[0], b[1], b[2], b[3]]))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lock_keys_are_stable_and_differ_between_projects() {
        let a = Uuid::parse_str("11111111-2222-3333-4444-555555555555").unwrap();
        let b = Uuid::parse_str("99999999-2222-3333-4444-555555555555").unwrap();
        assert_eq!(project_lock_key(a), project_lock_key(a));
        assert_ne!(project_lock_key(a), project_lock_key(b));
        assert_eq!(project_lock_key(a).0, 0x0050_4D48);
    }
}
