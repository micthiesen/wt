use serde_json::{Map, Number, Value};

pub const CURRENT_WT_STATE_VERSION: u64 = 19;

#[derive(Clone, Debug, PartialEq)]
pub struct MigrationOutcome {
    pub value: Value,
    pub from: u64,
    pub to: u64,
}

/// Missing, malformed, fractional, or negative versions are legacy version 0.
pub fn raw_wt_state_version(raw: &Value) -> u64 {
    raw.get("version")
        .and_then(Value::as_number)
        .and_then(|n| {
            n.as_u64().or_else(|| {
                let f = n.as_f64()?;
                (f.is_finite() && f >= 0.0 && f.fract() == 0.0 && f <= u64::MAX as f64)
                    .then_some(f as u64)
            })
        })
        .unwrap_or(0)
}

/// Run the current forward-only migration chain, retaining all unknown fields.
/// A payload from newer code is returned unchanged and is never down-stamped.
pub fn migrate_wt_state(raw: Value) -> MigrationOutcome {
    let from = raw_wt_state_version(&raw);
    if from > CURRENT_WT_STATE_VERSION {
        return MigrationOutcome {
            value: raw,
            from,
            to: from,
        };
    }

    let mut value = as_object_or_empty(raw);
    for to in (from + 1)..=CURRENT_WT_STATE_VERSION {
        match to {
            2 => {
                value
                    .entry("attentionSeenTs")
                    .or_insert(Value::Number(Number::from(0)));
            }
            3 => {
                value
                    .entry("edges")
                    .or_insert_with(|| Value::Array(Vec::new()));
            }
            15 => {
                value
                    .entry("remoteLayouts")
                    .or_insert_with(|| Value::Object(Map::new()));
            }
            19 => drop_notify_watches(&mut value),
            // v4-v14 and v16-v18 are compatibility boundaries with no data
            // transform (v16 added review-request dismissals, which wt no
            // longer reads). Their version steps still matter for downgrade
            // detection, just as they do in the original TypeScript chain.
            // v18: sections are explicit. The host adopts them once
            // (`explicitSections`); a v17 binary writing this state would
            // still prune emptied sections.
            _ => {}
        }
    }
    value.insert(
        "version".to_owned(),
        Value::Number(Number::from(CURRENT_WT_STATE_VERSION)),
    );
    MigrationOutcome {
        value: Value::Object(value),
        from,
        to: CURRENT_WT_STATE_VERSION,
    }
}

/// Watches lost their `notify` action. One that does nothing else is
/// cancelled; the rest keep their other actions.
fn drop_notify_watches(state: &mut Map<String, Value>) {
    let Some(watches) = state.get_mut("watches").and_then(Value::as_array_mut) else {
        return;
    };
    watches.retain_mut(|watch| {
        let Some(then) = watch.get_mut("then").and_then(Value::as_object_mut) else {
            return true;
        };
        if then.remove("notify").is_none() {
            return true;
        }
        ["unblock", "wake"]
            .iter()
            .any(|action| then.get(*action).is_some_and(|text| !text.is_null()))
    });
}

fn as_object_or_empty(value: Value) -> Map<String, Value> {
    match value {
        Value::Object(object) => object,
        _ => Map::new(),
    }
}
