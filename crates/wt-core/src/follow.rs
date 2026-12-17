//! Following a link: a session that was given a link an `mcp.event` rule
//! can follow (a chat thread, say) is told about what happens there until
//! it goes quiet. A [`Follow`] is that standing interest: who follows, what
//! an event's `data` must say to be about it, and what it adds to the
//! rule's one subscription. Every follow of a rule shares that subscription,
//! so a hundred followed threads cost one stream.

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
    /// it must equal.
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
}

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
        let value = |name: &str| {
            let own = [name.to_owned()];
            shape
                .keys
                .get(name)
                .map_or(own.as_slice(), Vec::as_slice)
                .iter()
                .find_map(|parameter| query_value(url, parameter))
                .map(str::to_owned)
        };
        let require = shape
            .require
            .iter()
            .map(|(field, template)| Some((field.clone(), render(template, value)?)))
            .collect::<Option<BTreeMap<_, _>>>()?;
        if require.is_empty() {
            return None;
        }
        let arguments = shape
            .arguments
            .iter()
            .filter_map(|(name, templates)| {
                let values = templates
                    .iter()
                    .filter_map(|template| render(template, value))
                    .collect::<Vec<_>>();
                (!values.is_empty()).then(|| (name.clone(), values))
            })
            .collect();
        Some(Self {
            key: serde_json::to_string(&require).unwrap_or_default(),
            owner: owner.to_owned(),
            url: url.to_owned(),
            require,
            arguments,
            created_at_ms: now_ms,
            active_at_ms: now_ms,
            label: None,
        })
    }

    /// Whether an event with this `data` is about what is followed.
    pub fn matches(&self, data: &Value) -> bool {
        self.require.iter().all(|(path, wanted)| {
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
        .filter_map(|entry| serde_json::from_value(entry.clone()).ok())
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

    fn follow(url: &str, owner: &str) -> Option<Follow> {
        let [keys, arguments] = tables();
        let require = BTreeMap::from([("parentMessageId".to_owned(), "{{thread}}".to_owned())]);
        Follow::from_link(
            FollowShape {
                link: LINK,
                keys: &keys,
                arguments: &arguments,
                require: &require,
            },
            url,
            owner,
            1_000,
        )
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

        assert!(reply.matches(&json!({"parentMessageId": "t1", "kind": "thread_reply"})));
        assert!(!reply.matches(&json!({"parentMessageId": "t2"})));
        assert!(!reply.matches(&json!({"parentMessageId": null})));
        assert!(!reply.matches(&json!({})));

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
        let state = json!({"mcpFollows": {"threads": [one, {"broken": true}]}});
        assert_eq!(
            stored_follows(&state, "threads"),
            std::slice::from_ref(&one)
        );
        assert!(stored_follows(&state, "other").is_empty());
        assert!(one.quiet_since(1_000 + 60, 60));
        assert!(!one.quiet_since(1_000 + 59, 60));
        assert_eq!(prompt_digest("a b\n c"), prompt_digest(" a\tb c "));
        assert_ne!(prompt_digest("a b"), prompt_digest("a c"));
        assert_eq!(template_names("x {{ a }} y {{b}}"), ["a", "b"]);
    }
}
