use super::*;
use crate::config::ContainerRuntimeType::{AppleContainer, Docker, Podman};
use serde_json::json;

#[test]
fn label_round_trips_canonical_numeric_limits_and_binding_names() {
    for (kind, record, values) in [
        (
            Podman,
            "1:1001:4096:cores:ram.size",
            json!({"cores":"1.001", "ram.size":"4096"}),
        ),
        (AppleContainer, "1:64000:200:_cpu:-", json!({"_cpu":"64"})),
        (Docker, "1:125:-:-:-", json!({})),
        (Docker, "1:-:344064:-:mem", json!({"mem":"344064"})),
    ] {
        let choice = Selection::parse(kind, record).unwrap();
        assert_eq!(choice.label(), record);
        assert_eq!(json!(choice.values()), values);
    }
    for n in [64, 65] {
        let record = format!("1:1000:-:{}:-", "x".repeat(n));
        assert_eq!(Selection::parse(Docker, &record).is_some(), n == 64);
    }
}

#[test]
fn label_rejects_invalid_or_noncanonical_choices_without_reflecting_input() {
    for raw in [
        "",
        "1",
        "2:2000:512:-:-",
        "1:2000:512:-",
        "1:2000:512:-:-:extra",
        "1:-:-:-:-",
        "1:+2000:-:-:-",
        "1:2000:0512:-:-",
        "1:002000:512:-:-",
        "1:124:512:-:-",
        "1:64001:-:-:-",
        "1:1000:127:-:-",
        "1:-:344065:-:-",
        "1:-:512:cores:-",
        "1:2000:-:-:ram",
        "1:2000:512:shared:shared",
        "1:2000:512::ram",
        "1:2000:512:.cpu:ram",
        "1:2000:512:cpu:x,y",
        "1:2000:512:cpu:-bad",
    ] {
        let labels = BTreeMap::from([(LABEL.into(), raw.into())]);
        let report = Report::from_labels(Docker, &labels, None, None);
        assert_eq!(
            json!(report),
            json!({"resource_error":"invalid_record"}),
            "{raw}"
        );
    }
    for record in ["1:1001:200:-:-", "1:1000:199:-:-"] {
        assert!(Selection::parse(Docker, record).is_some());
        assert!(Selection::parse(AppleContainer, record).is_none());
    }
}
