use niro::model::{
    text::{ElementId, VariableName},
    value::{Value, Variables},
};
use playlet_niro::{Binding, Outputs, Report};
use serde_json::{Value as Json, json};

fn replay(wire: &Json) -> anyhow::Result<Option<Report>> {
    let binding = Binding::new(&ElementId::new("convert")?)?;
    let vars = Variables::new().with(
        VariableName::new("convert_result")?,
        Value::Text(wire.to_string()),
    );
    binding.report(&vars)
}

#[test]
fn reports_obey_the_same_limits_on_construction_receipt_and_replay() {
    let key = "k".repeat(128);
    let value = "v".repeat(65536);
    let max_message = "m".repeat(4096);
    for (key, value, num, message, valid) in [
        (key.as_str(), value.as_str(), 1, max_message.as_str(), true),
        ("k", "", 128, "reason", true),
        ("k", "", 129, "reason", false),
        ("", "", 1, "reason", false),
        (&"k".repeat(129), "", 1, "reason", false),
        ("k", &"v".repeat(65537), 1, "reason", false),
        ("k", "", 1, "  ", false),
        ("k", "", 1, &"m".repeat(4097), false),
    ] {
        let mut outputs = Outputs::from([(key.to_owned(), value.to_owned())]);
        for n in 1..num {
            outputs.insert(n.to_string(), String::new());
        }
        let wire = json!({"status":"failure","message":message,"outputs":outputs});
        assert_eq!(Report::failure(message.into(), outputs).is_ok(), valid);
        assert_eq!(
            serde_json::from_value::<Report>(wire.clone()).is_ok(),
            valid
        );
        assert_eq!(replay(&wire).is_ok(), valid);
    }
}
