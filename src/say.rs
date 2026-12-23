//! What QuQu says. Every log line keeps its structured fields; `msg` is for people. Queries, alerts
//! and tests key on `event` and the fields, never on `msg`.
use serde_json::Value;

/// A field as people read it. None (no message at all) when it is missing.
fn f(e: &Value, key: &str) -> Option<String> {
    match e.get(key)? {
        Value::String(s) => Some(s.clone()),
        Value::Null => None,
        v => Some(v.to_string()),
    }
}

fn sha(e: &Value, key: &str) -> String {
    crate::util::clip(&f(e, key).unwrap_or_else(|| "?".into()), 8)
}

fn items(e: &Value, key: &str) -> Vec<String> {
    e[key].as_array().map_or_else(Vec::new, |a| a.iter().map(Value::to_string).collect())
}

fn cars(e: &Value) -> String {
    let c = items(e, "cars");
    if c.len() == 1 {
        format!("car {}", c[0])
    } else {
        format!("cars {}", c.join(", "))
    }
}

fn ticks(result: &str) -> &'static [&'static str] {
    match result {
        "idle" => &[
            "Platform's empty. Polishing the buffers.",
            "No passengers. The Fat Controller checks his pocket watch.",
            "All quiet on the line. Steam up, ready to roll.",
            "Still on track. Assign me a merge request and I'll choo-choose it.",
            "Quiet as Thomas's shed on a Sunday.",
            "Loco-motivation: maximum. Merge requests: zero.",
        ],
        "waiting" => &[
            "Passengers on the platform ({queue}), listening for their own pipelines to whistle.",
            "Passengers on the platform ({queue}). No green ticket, no ride.",
        ],
        "testing" => &[
            "Chuffing along: {cars} on the test track, {queue} on the platform.",
            "Puff, puff: {cars} out testing. Nobody pull the emergency cord.",
            "{cars} on the test track. Gordon would call this slow.",
        ],
        "built" => &["New carriages coupled: {cars} heading out."],
        "landing" => &["Now arriving at main."],
        "merged" => &["Another happy arrival. All change at main."],
        "stopped" => &["Someone was put off at the next station. The rest of the train rolls on."],
        "halted" => &["Held at a red signal. Not moving until it clears."],
        "landing-aborted" => &["Overshot the platform; backing up for another go."],
        _ => &[],
    }
}

fn tick(e: &Value) -> Option<String> {
    let lines = ticks(e["result"].as_str()?);
    let beat = e["beat"].as_u64().unwrap_or(0) as usize;
    let line = lines.get(beat.checked_rem(lines.len())?)?;
    let n = e["cars"].as_u64().unwrap_or(0);
    let cars = format!("{n} car{}", if n == 1 { "" } else { "s" });
    let queue = format!("{} waiting", e["queue"].as_u64().unwrap_or(0));
    Some(line.replace("{cars}", &cars).replace("{queue}", &queue))
}

/// The `msg` for a log event, or None. A missing field means no message, never a failure.
pub fn narrate(event: &str, e: &Value) -> Option<String> {
    let car = || f(e, "car");
    let mr = || f(e, "mr");
    Some(match event {
        "tick" => return tick(e),
        "enqueued" => format!("All aboard! !{} has a ticket to main. Seat {} in the queue.", mr()?, f(e, "seq")?),
        "car-built" => {
            let members = items(e, "members");
            if members.len() > 1 {
                let ahead: Vec<String> = members[..members.len() - 1].iter().map(|m| format!("!{m}")).collect();
                format!("Coupling car {}: !{} hitched behind {}, leaving {}.", car()?, mr()?, ahead.join(", "), sha(e, "base"))
            } else {
                format!("Coupling car {}: !{} rides up front, leaving {}.", car()?, mr()?, sha(e, "base"))
            }
        }
        "car-opened" => {
            let on = if e["car_mr"].is_number() { format!("!{}", f(e, "car_mr")?) } else { f(e, "car_mr")? };
            format!("Car {} is out on the test track ({on}). Full steam ahead.", car()?)
        }
        "pipeline-requested" => format!("Car {} won't get up steam. Shovelling more coal into the pipeline.", car()?),
        "car-passed" => format!("Car {} cleared the signal: pipeline {} is green. A Really Useful Engine.", car()?, f(e, "pipeline")?),
        "own-passed" => format!("!{} punched its own ticket. Car {} is clear to arrive.", mr()?, car()?),
        "car-retried" => format!("Signal failure on car {}. Giving pipeline {} one more go.", car()?, f(e, "pipeline")?),
        "own-retried" => format!("!{} missed its connection. Pipeline {} gets one more go.", mr()?, f(e, "pipeline")?),
        "car-retriggered" => format!("Car {} gets a fresh set of track: {} pushed, one more run.", car()?, sha(e, "head")),
        "own-retriggered" if e["head"] == "refused" => format!("The retrigger push for !{} was refused.", mr()?),
        "own-retriggered" => format!("!{} gets one more run on {}.", mr()?, sha(e, "head")),
        "car-failed" => format!("Off the rails! Car {} derailed: {}.", car()?, f(e, "reason")?),
        "blocked" => format!("!{} waits in a siding: it would collide with the cars ahead.", mr()?),
        "discarded" => format!("Change of plan on the line: {}. Uncoupling {} and re-forming the train.", f(e, "reason")?, cars(e)),
        "stopped" => format!("Tickets, please. !{} has caused confusion and delay ({}), and the Fat Controller puts it off at the next station. Note left on the platform.", mr()?, f(e, "reason")?),
        "withdrawn" => format!("!{} got off before the whistle blew ({}).", mr()?, f(e, "reason")?),
        "landing" => format!("Now arriving at main: {}, {} to {}. Please mind the gap.", cars(e), sha(e, "old"), sha(e, "new")),
        "target-push" if e["ok"] == true => format!("Right on schedule: main is now {}. Absolutely chuffed.", sha(e, "new")),
        "target-push" => "The points were against us on main. Checking where it went.".into(),
        "merged" => format!("!{} has reached its destination. Thank you for travelling with QuQu.", mr()?),
        "landed-unmarked" => format!("!{} made it to main, but GitLab never punched its ticket.", mr()?),
        "landing-aborted" if e["ejected"] == true => format!(
            "Overshot the platform {} times ({}). Putting the stuck carriage in a siding so the rest of the train can roll on.",
            f(e, "failures").unwrap_or_else(|| "?".into()),
            f(e, "reason")?
        ),
        "landing-aborted" => format!("Overshot the platform: {}. Backing up for another go (attempt {}).", f(e, "reason")?, f(e, "failures").unwrap_or_else(|| "?".into())),
        "car-open-failed" => format!("The points aren't set for car {} yet (HTTP {}). Waiting at the signal.", car()?, f(e, "status")?),
        "car-push-failed" => format!("Car {} couldn't leave the yard. Trying again next pass.", car()?),
        "cleanup-failed" => format!("Couldn't shunt {} to the scrapyard. Trying again next pass.", f(e, "branch")?),
        "report-failed" => format!("Couldn't pin the notice on !{}'s platform. Trying again next pass.", mr()?),
        "halted" => format!("Signal failure: {}. Holding at the platform until it clears.", f(e, "reason")?),
        "unhalted" => format!("Green signal at last ({} has cleared). Rolling again.", f(e, "reason")?),
        "error" => format!("Leaves on the line: {}. Holding until the next tick.", f(e, "error")?),
        "conflict" => "Two drivers grabbed the same lever. Stepping back for a tick.".into(),
        "stopped-by-sigterm" => "End of the line. Heading back to the shed.".into(),
        "listening" => format!("Station open at {}.", f(e, "address")?),
        "disabled" => format!("Out of service: {} stays in the shed until TRAIN_ENABLED is true.", f(e, "train")?),
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn every_event_the_train_logs_has_a_saying() {
        let e = json!({"mr": 1, "seq": 1, "car": 1, "car_mr": 2, "base": "a", "head": "b", "members": [1, 2],
                       "pipeline": 3, "reason": "r", "cars": [1], "old": "a", "new": "b", "ok": true,
                       "failures": 1, "status": 400, "branch": "x", "error": "e", "train": "t", "address": "a"});
        for source in [include_str!("train.rs"), include_str!("service.rs")] {
            for call in source.split("log(\"").skip(1) {
                let name = call.split('"').next().unwrap();
                if name != "tick" {
                    assert!(narrate(name, &e).is_some(), "{name}");
                }
            }
        }
    }

    #[test]
    fn missing_fields_never_break_logging_and_ticks_rotate() {
        assert_eq!(narrate("enqueued", &json!({})), None);
        let say = |beat| narrate("tick", &json!({"result": "testing", "beat": beat, "cars": 1, "queue": 2})).unwrap();
        assert_ne!(say(0), say(1));
        assert!(say(0).contains("1 car on") && say(0).contains("2 waiting"));
        let ejected = narrate("landing-aborted", &json!({"reason": "stuck", "failures": 5, "ejected": true})).unwrap();
        assert!(ejected.contains("5 times") && ejected.contains("siding"), "{ejected}");
    }
}
