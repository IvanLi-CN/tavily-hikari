//! Canonical Groups warm-slot gate coverage that needs no database.
//!
//! The slot action is pure, so it is pinned here instead of beside the PostgreSQL fixtures in
//! `alert_projection_canonical_slots`.

use crate::store::AdminAlertsCanonicalSlotAction;

#[test]
fn canonical_groups_slot_serves_the_published_snapshot_while_the_revision_holds() {
    // A projection slice that only advances a source cursor bumps that source's
    // generation counter without writing a row, so the revision alone decides that
    // the published snapshot still covers every projected row.
    assert_eq!(
        crate::store::admin_alert_canonical_groups_slot_action(0, 2, 17, 17, false),
        AdminAlertsCanonicalSlotAction::ServePublished
    );
    // A slot that published a staged build in this attempt must deliver that model
    // even after the projection moved past its captured revision.
    assert_eq!(
        crate::store::admin_alert_canonical_groups_slot_action(0, 2, 17, 19, true),
        AdminAlertsCanonicalSlotAction::ServePublished
    );
}

#[test]
fn canonical_groups_slot_stages_a_build_once_the_projection_revision_advances() {
    assert_eq!(
        crate::store::admin_alert_canonical_groups_slot_action(0, 2, 17, 18, false),
        AdminAlertsCanonicalSlotAction::StartBuild
    );
    // Without a published generation every slot stages the first snapshot.
    assert_eq!(
        crate::store::admin_alert_canonical_groups_slot_action(0, 0, 17, 17, true),
        AdminAlertsCanonicalSlotAction::StartBuild
    );
}

#[test]
fn canonical_groups_slot_resumes_a_staged_build_past_fence_advances() {
    assert_eq!(
        crate::store::admin_alert_canonical_groups_slot_action(3, 2, 17, 42, false),
        AdminAlertsCanonicalSlotAction::ResumeBuild
    );
}
