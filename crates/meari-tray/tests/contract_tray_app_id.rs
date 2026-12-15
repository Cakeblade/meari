//! Contract tests for the tray's notification source (docs/plans/M6.md "M6-d 설계" d-02, M6-0
//! measurements A–E): the tray names Meari's app id only while `meari install`'s registration
//! has a non-empty `DisplayName`, because Windows silently drops toasts from an unregistered id.
//! Platform-independent: the decision is a pure function of the registered display name.
//! Written by the lead before the implementation; workers must not edit this file.

use meari_core::api::APP_USER_MODEL_ID;
use meari_tray::notification_app_id;

#[test]
fn the_app_id_is_used_only_with_a_registered_display_name() {
    assert_eq!(notification_app_id(Some("Meari")), Some(APP_USER_MODEL_ID));
    assert_eq!(
        notification_app_id(Some("Anything")),
        Some(APP_USER_MODEL_ID)
    );
    for missing in [None, Some(""), Some("   ")] {
        assert_eq!(
            notification_app_id(missing),
            None,
            "{missing:?}: no app id, so Windows shows the default source"
        );
    }
}
