//! v1.0.7 subagent result debt (`owed_result_count` / `has_live_for_session`).

use hermes_agent_rs::delegate::{
    abandon_live_subagent, finish_live_subagent, has_live_for_session, owed_result_count,
    register_live_subagent, remove_subagent_record, LiveSubagent,
};

#[test]
fn owed_result_count_tracks_live_children_owned_by_the_parent() {
    let parent = format!(
        "v107-owed-parent-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    );
    let other = format!("{parent}-other");
    let first = format!("{parent}-child-1");
    let second = format!("{parent}-child-2");
    let foreign = format!("{parent}-foreign");
    let abandoned = format!("{parent}-abandoned");

    assert_eq!(owed_result_count(&parent), 0);
    assert!(!has_live_for_session(&parent));

    register_live_subagent(LiveSubagent::new(&first, &parent, "first goal"));
    register_live_subagent(LiveSubagent::new(&second, &parent, "second goal"));
    register_live_subagent(LiveSubagent::new(&foreign, &other, "someone else"));
    register_live_subagent(LiveSubagent::new(&abandoned, &parent, "never ran"));

    assert_eq!(owed_result_count(&parent), 3);
    assert!(has_live_for_session(&parent));
    assert_eq!(owed_result_count(&other), 1);

    // A finished child's report is handed to the parent in the same step it leaves live.
    finish_live_subagent(&first, Some("done"));
    assert_eq!(owed_result_count(&parent), 2);

    // A child that never started is not owed.
    abandon_live_subagent(&abandoned);
    assert_eq!(owed_result_count(&parent), 1);

    finish_live_subagent(&second, Some("done"));
    assert_eq!(owed_result_count(&parent), 0);
    assert!(!has_live_for_session(&parent));
    assert_eq!(owed_result_count(&other), 1);

    remove_subagent_record(&first);
    remove_subagent_record(&second);
    remove_subagent_record(&foreign);
    remove_subagent_record(&abandoned);
    assert_eq!(owed_result_count(&other), 0);
}
