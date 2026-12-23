//! `agent`: each case in a child test process, since a variable is the whole process's.

mod support;

use eevee_os::agent::{AGENT_VAR, started_by_agent};
use support::in_child;

#[test]
fn a_process_with_the_variable_was_started_by_an_agent() {
    if in_child(
        "a_process_with_the_variable_was_started_by_an_agent",
        &[(AGENT_VAR, "chat-1")],
    ) {
        assert!(started_by_agent());
    }
}

#[test]
fn a_process_without_it_was_not() {
    if in_child("a_process_without_it_was_not", &[]) {
        assert!(!started_by_agent());
    }
}

#[test]
fn an_empty_variable_still_marks_an_agent() {
    // Set, even to nothing, is the mark: an agent's CLI passes it on as the product set it.
    if in_child("an_empty_variable_still_marks_an_agent", &[(AGENT_VAR, "")]) {
        assert!(started_by_agent());
    }
}
