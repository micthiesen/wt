//! Following a link: a session that was given a link an `mcp.event` rule
//! can follow (a chat thread, say) is told about what happens there until
//! it goes quiet. A [`Follow`] is that standing interest: who follows, what
//! an event's `data` must say to be about it, and what it adds to the
//! rule's one subscription. Every follow of a rule shares that subscription,
//! so a hundred followed threads cost one stream.
//!
//! A link that names the place (a channel) and no thing in it can be
//! followed too, when asked for: every event whose own `url` is in that
//! place is about it. That takes no configuration of its own, so a
//! temporary watch on a channel is a command and not a rule.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

/// The owner that is the manager session rather than a worktree.
pub const MANAGER_OWNER: &str = "_fleet";

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Follow {
    /// What is followed, the same for every owner of it: the rendered
    /// `where` table.
    pub key: String,
    /// A worktree's slug, or [`MANAGER_OWNER`].
    pub owner: String,
    pub url: String,
    /// A field of an event's `data` (dotted for a nested one) to the string
    /// it must equal. A followed place has instead, for each part of its
    /// link (`channel`, say), `url?<part>` to the value an event's `url`
    /// must carry. It is kept here and not in a field of its own because
    /// builds from before places rewrite every follow of a rule through
    /// their own `Follow`: they keep this table, and match no event on it.
    #[serde(rename = "where")]
    pub require: BTreeMap<String, String>,
    /// What this follow adds to the subscription's list arguments.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub arguments: BTreeMap<String, Vec<String>>,
    pub created_at_ms: i64,
    /// When it was last given or last had an event: quiet is counted from
    /// here.
    pub active_at_ms: i64,
    /// A name for it, from the last event's `data`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    /// Why the owner follows it, in its own words (`wt follow --note`):
    /// delivered with each event, outside the untrusted fence. Stored
    /// beside the follows (`mcpFollowNotes`), where an older build's
    /// rewrite of them cannot drop it; [`stored_follows`] puts it back.
    #[serde(skip)]
    pub note: Option<String>,
}

/// What marks a `where` entry as a part of a followed place's link.
const PLACE: &str = "url?";

/// Where a follow's note is kept under its rule in `mcpFollowNotes`. A
/// slug has no space, so an owner's notes are those that start with it.
pub fn note_id(owner: &str, key: &str) -> String {
    format!("{owner} {key}")
}

/// Longest note a follow keeps.
pub const NOTE_CHARS: usize = 2_000;

/// How a rule reads a link, from its configuration.
#[derive(Clone, Copy, Debug)]
pub struct FollowShape<'a> {
    /// A link is one this rule follows when it starts with this.
    pub link: &'a str,
    /// A template name to the query parameters that may hold it, tried in
    /// order. A name not listed is the query parameter of that name.
    pub keys: &'a BTreeMap<String, Vec<String>>,
    pub arguments: &'a BTreeMap<String, Vec<String>>,
    pub require: &'a BTreeMap<String, String>,
}

impl FollowShape<'_> {
    /// What following `url` adds to the subscription: each argument's
    /// values the link has the parts for.
    fn added(&self, url: &str) -> BTreeMap<String, Vec<String>> {
        let value = |name: &str| link_value(self.keys, url, name).map(str::to_owned);
        self.arguments
            .iter()
            .filter_map(|(name, templates)| {
                let values = templates
                    .iter()
                    .filter_map(|template| render(template, value))
                    .collect::<Vec<_>>();
                (!values.is_empty()).then(|| (name.clone(), values))
            })
            .collect()
    }
}

/// The `{{name}}`s a template uses, in order.
pub fn template_names(template: &str) -> Vec<&str> {
    let mut names = Vec::new();
    let mut rest = template;
    while let Some(start) = rest.find("{{") {
        let after = &rest[start + 2..];
        let Some(end) = after.find("}}") else {
            break;
        };
        names.push(after[..end].trim());
        rest = &after[end + 2..];
    }
    names
}

/// `template` with each `{{name}}` replaced, or `None` when a name has no
/// value.
fn render(template: &str, value: impl Fn(&str) -> Option<String>) -> Option<String> {
    let mut out = String::new();
    let mut rest = template;
    while let Some(start) = rest.find("{{") {
        let after = &rest[start + 2..];
        let Some(end) = after.find("}}") else {
            break;
        };
        out.push_str(&rest[..start]);
        out.push_str(&value(after[..end].trim())?);
        rest = &after[end + 2..];
    }
    out.push_str(rest);
    Some(out)
}

/// A query parameter's value when it is an identifier: letters, digits and
/// `-._~`. Anything else is left out, since the value goes to a server as an
/// argument and into a prompt.
fn query_value<'u>(url: &'u str, name: &str) -> Option<&'u str> {
    let query = url.split_once('?')?.1;
    let query = query.split_once('#').map_or(query, |(query, _)| query);
    query
        .split('&')
        .filter_map(|pair| pair.split_once('='))
        .find(|(key, _)| *key == name)
        .map(|(_, value)| value)
        .filter(|value| {
            !value.is_empty()
                && value.len() <= 128
                && value
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || "-._~".contains(c))
        })
}

/// What a link gives the template name `name`: the first present of the
/// query parameters `keys` lists for it, or the parameter of that name.
fn link_value<'u>(
    keys: &BTreeMap<String, Vec<String>>,
    url: &'u str,
    name: &str,
) -> Option<&'u str> {
    match keys.get(name) {
        Some(parameters) => parameters
            .iter()
            .find_map(|parameter| query_value(url, parameter)),
        None => query_value(url, name),
    }
}

/// Whether `url` is a link of this shape: `link` itself, or `link` and
/// then a path, a query or a fragment.
fn under(url: &str, link: &str) -> bool {
    url.strip_prefix(link)
        .is_some_and(|rest| rest.is_empty() || rest.starts_with(['/', '?', '#']))
}

/// The links of this shape in `text`, in order, each once.
pub fn links_in<'t>(text: &'t str, link: &str) -> Vec<&'t str> {
    let mut found = Vec::new();
    if link.is_empty() {
        return found;
    }
    let mut from = 0;
    while let Some(at) = text[from..].find(link) {
        let start = from + at;
        let tail = &text[start..];
        let end = tail
            .find(|c: char| c.is_whitespace() || c.is_control() || "<>\"'`)]}|\\".contains(c))
            .unwrap_or(tail.len());
        let url = tail[..end].trim_end_matches(['.', ',', ';', ':', '!', '?']);
        if under(url, link) && !found.contains(&url) {
            found.push(url);
        }
        from = start + link.len();
    }
    found
}

impl Follow {
    /// The follow `url` asks for under `shape`, or `None` when it is not
    /// such a link or lacks what the shape's `where` needs. An argument
    /// value whose parameter the link lacks is left out.
    pub fn from_link(shape: FollowShape<'_>, url: &str, owner: &str, now_ms: i64) -> Option<Self> {
        if !under(url, shape.link) {
            return None;
        }
        let value = |name: &str| link_value(shape.keys, url, name).map(str::to_owned);
        let require = shape
            .require
            .iter()
            .map(|(field, template)| Some((field.clone(), render(template, value)?)))
            .collect::<Option<BTreeMap<_, _>>>()?;
        if require.is_empty() {
            return None;
        }
        Some(Self {
            key: serde_json::to_string(&require).unwrap_or_default(),
            owner: owner.to_owned(),
            url: url.to_owned(),
            require,
            arguments: shape.added(url),
            created_at_ms: now_ms,
            active_at_ms: now_ms,
            label: None,
            note: None,
        })
    }

    /// The follow of the place `url` names, for a link that names no thing
    /// `where` needs: the parts of it the subscription is narrowed by
    /// (the names in the shape's `arguments`), which an event's own `url`
    /// must then carry. `None` for a link to a thing, another shape's link,
    /// or one that names no such part. Only asked for by name
    /// (`wt follow <link>`): a link in a prompt never follows a place.
    pub fn place_from_link(
        shape: FollowShape<'_>,
        url: &str,
        owner: &str,
        now_ms: i64,
    ) -> Option<Self> {
        if !under(url, shape.link) || Self::from_link(shape, url, owner, now_ms).is_some() {
            return None;
        }
        let require = shape
            .arguments
            .values()
            .flatten()
            .flat_map(|template| template_names(template))
            .filter_map(|name| {
                Some((
                    format!("{PLACE}{name}"),
                    link_value(shape.keys, url, name)?.to_owned(),
                ))
            })
            .collect::<BTreeMap<_, _>>();
        if require.is_empty() {
            return None;
        }
        Some(Self {
            key: serde_json::to_string(&require).unwrap_or_default(),
            owner: owner.to_owned(),
            url: url.to_owned(),
            require,
            arguments: shape.added(url),
            created_at_ms: now_ms,
            active_at_ms: now_ms,
            label: None,
            note: None,
        })
    }

    pub fn is_place(&self) -> bool {
        !self.require.is_empty() && self.require.keys().all(|field| field.starts_with(PLACE))
    }

    /// Whether an event with this `data` is about what is followed. A
    /// place is read from the event's `url` with the rule's `shape`.
    pub fn matches(&self, shape: FollowShape<'_>, data: &Value) -> bool {
        if self.is_place() {
            return data.get("url").and_then(Value::as_str).is_some_and(|url| {
                under(url, shape.link)
                    && self.require.iter().all(|(field, wanted)| {
                        link_value(shape.keys, url, field.trim_start_matches(PLACE))
                            == Some(wanted.as_str())
                    })
            });
        }
        // A follow that names nothing is about nothing.
        !self.require.is_empty()
            && self.require.iter().all(|(path, wanted)| {
                path.split('.')
                    .try_fold(data, |value, segment| value.as_object()?.get(segment))
                    .and_then(Value::as_str)
                    == Some(wanted.as_str())
            })
    }

    pub fn quiet_since(&self, now_ms: i64, quiet_ms: i64) -> bool {
        now_ms.saturating_sub(self.active_at_ms) >= quiet_ms
    }

    pub fn for_manager(&self) -> bool {
        self.owner == MANAGER_OWNER
    }
}

/// A rule's arguments with what its follows add: each follow's values join
/// the list of that name, sorted and once each, after the rule's own.
pub fn merged_arguments(
    base: &BTreeMap<String, Value>,
    follows: &[Follow],
) -> BTreeMap<String, Value> {
    let mut added = BTreeMap::<&str, Vec<&str>>::new();
    for follow in follows {
        for (name, values) in &follow.arguments {
            added
                .entry(name)
                .or_default()
                .extend(values.iter().map(String::as_str));
        }
    }
    let mut merged = base.clone();
    for (name, mut values) in added {
        values.sort_unstable();
        values.dedup();
        let mut list = match merged.get(name) {
            Some(Value::Array(own)) => own.clone(),
            _ => Vec::new(),
        };
        for value in values {
            let value = Value::from(value);
            if !list.contains(&value) {
                list.push(value);
            }
        }
        merged.insert(name.to_owned(), Value::Array(list));
    }
    merged
}

/// The follows stored for `rule` in wt state.
pub fn stored_follows(state: &Value, rule: &str) -> Vec<Follow> {
    state["mcpFollows"][rule]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|entry| serde_json::from_value::<Follow>(entry.clone()).ok())
        .map(|mut follow| {
            follow.note = state["mcpFollowNotes"][rule][note_id(&follow.owner, &follow.key)]
                .as_str()
                .map(str::to_owned);
            follow
        })
        .collect()
}

/// What tells a prompt wt delivered from one a person typed: the text's
/// digest with its whitespace removed, since a terminal paste may rewrap it.
pub fn prompt_digest(text: &str) -> String {
    let mut hasher = Sha256::new();
    for part in text.split_whitespace() {
        hasher.update(part.as_bytes());
    }
    hasher
        .finalize()
        .iter()
        .take(16)
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const LINK: &str = "https://app.example.com/chats";

    fn tables() -> [BTreeMap<String, Vec<String>>; 2] {
        let list = |items: &[&str]| items.iter().map(|item| (*item).to_owned()).collect();
        [
            BTreeMap::from([("thread".to_owned(), list(&["thread", "message"]))]),
            BTreeMap::from([
                ("channel_ids".to_owned(), list(&["{{channel}}"])),
                ("conversation_ids".to_owned(), list(&["{{conversation}}"])),
            ]),
        ]
    }

    fn with_shape<T>(run: impl FnOnce(FollowShape<'_>) -> T) -> T {
        let [keys, arguments] = tables();
        let require = BTreeMap::from([("parentMessageId".to_owned(), "{{thread}}".to_owned())]);
        run(FollowShape {
            link: LINK,
            keys: &keys,
            arguments: &arguments,
            require: &require,
        })
    }

    fn follow(url: &str, owner: &str) -> Option<Follow> {
        with_shape(|shape| Follow::from_link(shape, url, owner, 1_000))
    }

    fn place(url: &str) -> Option<Follow> {
        with_shape(|shape| Follow::place_from_link(shape, url, "one", 1_000))
    }

    fn about(follow: &Follow, data: Value) -> bool {
        with_shape(|shape| follow.matches(shape, &data))
    }

    #[test]
    fn a_link_to_a_place_follows_every_event_whose_url_is_in_it() {
        let channel = place("https://app.example.com/chats?channel=c1&brand=b").unwrap();
        assert!(channel.is_place());
        assert_eq!(
            channel.require,
            BTreeMap::from([("url?channel".to_owned(), "c1".to_owned())])
        );
        assert_eq!(channel.arguments["channel_ids"], ["c1"]);
        // A build from before places reads the table as fields of `data`,
        // which no event has: it matches nothing instead of everything.
        let old_data = json!({"url": "x", "channel": "c1"});
        assert!(!channel.require.iter().all(|(path, wanted)| {
            path.split('.')
                .try_fold(&old_data, |value, segment| value.as_object()?.get(segment))
                .and_then(Value::as_str)
                == Some(wanted.as_str())
        }));
        // Whatever else the address carries, it is the same place.
        assert_eq!(
            channel.key,
            place("https://app.example.com/chats?channel=c1")
                .unwrap()
                .key
        );
        let thread = follow("https://app.example.com/chats?channel=c1&thread=t1", "one").unwrap();
        assert_ne!(channel.key, thread.key);

        let url = |query: &str| json!({"parentMessageId": "t1", "url": format!("{LINK}?{query}")});
        assert!(about(&channel, url("channel=c1&message=m1")));
        assert!(about(&channel, url("message=m2&thread=t1&channel=c1")));
        assert!(!about(&channel, url("channel=c2&message=m1")));
        assert!(!about(&channel, url("conversation=d1&message=m1")));
        assert!(!about(&channel, json!({"parentMessageId": "t1"})));
        assert!(!about(
            &channel,
            json!({"url": "https://evil.example.com/chats?channel=c1"})
        ));
        let direct = place("https://app.example.com/chats?conversation=d1").unwrap();
        assert!(about(&direct, url("conversation=d1&message=m1")));
        assert!(!about(&direct, url("channel=c1&message=m1")));

        // A link to a thing is not a place, nor is one that names no part
        // the subscription is narrowed by, nor another shape's link.
        for link in [
            "https://app.example.com/chats?channel=c1&thread=t1",
            "https://app.example.com/chats?channel=c1&message=m1",
            "https://app.example.com/chats?brand=b",
            "https://app.example.com/chats",
            "https://app.example.com/chatsx?channel=c1",
            "https://app.example.com/chats?channel=a%20b",
        ] {
            assert_eq!(place(link), None, "{link}");
        }
        // A stored follow that names nothing matches nothing.
        let mut empty = thread;
        empty.require.clear();
        assert!(!about(&empty, url("channel=c1&thread=t1")));
    }

    #[test]
    fn a_link_names_what_is_followed_and_what_the_subscription_needs() {
        let reply = follow(
            "https://app.example.com/chats?channel=c1&brand=b&message=m9&thread=t1",
            "one",
        )
        .unwrap();
        assert_eq!(reply.require["parentMessageId"], "t1");
        assert_eq!(reply.arguments["channel_ids"], ["c1"]);
        assert!(!reply.arguments.contains_key("conversation_ids"));
        // A link to a top-level message follows the thread under it.
        let top = follow(
            "https://app.example.com/chats?conversation=d1&message=t1",
            "two",
        )
        .unwrap();
        assert_eq!(top.key, reply.key);
        assert_eq!(top.arguments["conversation_ids"], ["d1"]);

        assert!(about(
            &reply,
            json!({"parentMessageId": "t1", "kind": "thread_reply"})
        ));
        assert!(!about(&reply, json!({"parentMessageId": "t2"})));
        assert!(!about(&reply, json!({"parentMessageId": null})));
        assert!(!about(&reply, json!({})));

        // Not this shape's link, nothing to match on, or a value that is
        // no identifier.
        for url in [
            "https://app.example.com/chatsx?thread=t1",
            "https://evil.example.com/?u=https://app.example.com/chats?thread=t1",
            "https://app.example.com/chats?channel=c1",
            "https://app.example.com/chats?thread=a%20b",
            "https://app.example.com/chats?thread=",
        ] {
            assert_eq!(follow(url, "one"), None, "{url}");
        }
    }

    #[test]
    fn links_are_found_in_prose_once_each_without_their_punctuation() {
        let text = "look at https://app.example.com/chats?channel=c&thread=t1, then\n(https://app.example.com/chats?thread=t2). Again https://app.example.com/chats?channel=c&thread=t1 and https://app.example.com/chatsx?thread=t3";
        assert_eq!(
            links_in(text, LINK),
            [
                "https://app.example.com/chats?channel=c&thread=t1",
                "https://app.example.com/chats?thread=t2"
            ]
        );
        assert!(links_in("nothing here", LINK).is_empty());
        assert!(links_in(text, "").is_empty());
    }

    #[test]
    fn follows_join_the_rules_lists_in_one_stable_order() {
        let base = BTreeMap::from([
            ("kinds".to_owned(), json!(["message", "thread_reply"])),
            ("channel_ids".to_owned(), json!(["c0"])),
        ]);
        let a = follow("https://app.example.com/chats?channel=c2&thread=t1", "one").unwrap();
        let b = follow("https://app.example.com/chats?channel=c1&thread=t2", "two").unwrap();
        let c = follow("https://app.example.com/chats?channel=c0&thread=t3", "two").unwrap();
        let merged = merged_arguments(&base, &[a.clone(), b.clone(), c.clone()]);
        assert_eq!(merged["channel_ids"], json!(["c0", "c1", "c2"]));
        assert_eq!(merged["kinds"], base["kinds"]);
        assert_eq!(merged, merged_arguments(&base, &[c, b, a]));
        assert_eq!(merged_arguments(&base, &[]), base);
    }

    #[test]
    fn a_follow_round_trips_through_state_and_a_digest_ignores_rewrapping() {
        let one = follow("https://app.example.com/chats?channel=c&thread=t1", "one").unwrap();
        let mut state = json!({"mcpFollows": {"threads": [one, {"broken": true}]}});
        assert_eq!(
            stored_follows(&state, "threads"),
            std::slice::from_ref(&one)
        );
        // The note is kept beside the follows and read back with them.
        state["mcpFollowNotes"]["threads"][note_id("one", &one.key)] = json!("why");
        assert_eq!(
            stored_follows(&state, "threads")[0].note.as_deref(),
            Some("why")
        );
        assert!(
            !json!(stored_follows(&state, "threads"))
                .to_string()
                .contains("why")
        );
        assert!(stored_follows(&state, "other").is_empty());
        assert!(one.quiet_since(1_000 + 60, 60));
        assert!(!one.quiet_since(1_000 + 59, 60));
        assert_eq!(prompt_digest("a b\n c"), prompt_digest(" a\tb c "));
        assert_ne!(prompt_digest("a b"), prompt_digest("a c"));
        assert_eq!(template_names("x {{ a }} y {{b}}"), ["a", "b"]);
    }
}
