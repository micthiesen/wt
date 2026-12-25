//! What people with access to the repository wrote on an open pull request:
//! conversation comments, and reviews with their inline comments.
//!
//! [`remarks`] is the one place that decides whose words count, because they
//! end up in an agent's prompt. It drops:
//!
//! - bots: accounts GitHub types as `Bot`, which is what every GitHub App
//!   posts as whatever it posts (a comment, a review, inline comments),
//!   logins ending in `[bot]`, the review bot, and `[github] bot_logins`.
//!   Check annotations are no comments and are never read;
//! - anyone who is not an owner, a member or a collaborator: on a public
//!   repository a stranger may comment;
//! - the signed-in account, which is the one agents post as.
//!
//! The batched read of every pull request brings only who wrote what and
//! when. The text is read when it is needed, for the remarks that need it,
//! together with which threads are resolved by then.

use std::collections::{HashMap, HashSet};

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// How much of one comment is passed on. Past this it is read on GitHub.
const BODY_CHARS: usize = 6_000;

/// One conversation comment, or one review with its inline comments (GitHub
/// makes a reply to an inline comment a review of its own).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Remark {
    pub id: String,
    pub author: String,
    /// When others could first see it, in GitHub's clock (RFC 3339, UTC).
    pub at: String,
    /// It is a review that requests changes.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub changes_requested: bool,
}

/// One comment's text, as GitHub holds it when it is asked for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RemarkText {
    pub author: String,
    pub url: String,
    /// The file and line of an inline comment. A comment on code that has
    /// changed since keeps the line it was written on.
    pub place: Option<(String, Option<u64>)>,
    pub body: String,
}

/// Whether `author` is a person, not a bot. `bots` are logins of accounts
/// GitHub calls users and that are none.
pub(crate) fn person(author: Option<&Value>, review_bot: &str, bots: &[String]) -> bool {
    let Some(author) = author else { return false };
    let Some(login) = author.get("login").and_then(Value::as_str) else {
        return false;
    };
    let bare = |login: &str| login.trim_end_matches("[bot]").to_ascii_lowercase();
    let name = bare(login);
    author.get("__typename").and_then(Value::as_str) != Some("Bot")
        && !login.ends_with("[bot]")
        && name != bare(review_bot)
        && !bots.iter().any(|bot| bare(bot) == name)
}

/// The remarks of the pull request `pr` that count, oldest first, from the
/// `said` and `gave` lists of the batched query.
pub(crate) fn remarks(pr: &Value, review_bot: &str, bots: &[String]) -> Vec<Remark> {
    let mut remarks: Vec<Remark> = [("said", "createdAt"), ("gave", "submittedAt")]
        .into_iter()
        .flat_map(|(list, at)| {
            pr.pointer(&format!("/{list}/nodes"))
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .map(move |node| (node, at))
        })
        .filter(|(node, _)| {
            // An answer GitHub leaves out is not "someone else".
            node.get("viewerDidAuthor").and_then(Value::as_bool) == Some(false)
                && matches!(
                    text(node, "authorAssociation").as_deref(),
                    Some("OWNER" | "MEMBER" | "COLLABORATOR")
                )
                && person(node.get("author"), review_bot, bots)
        })
        .filter_map(|(node, at)| {
            Some(Remark {
                id: text(node, "id")?,
                author: text(node.get("author")?, "login")?,
                at: text(node, at)?,
                changes_requested: text(node, "state").as_deref() == Some("CHANGES_REQUESTED"),
            })
        })
        .collect();
    remarks.sort_by(|a, b| (&a.at, &a.id).cmp(&(&b.at, &b.id)));
    remarks
}

fn text(node: &Value, key: &str) -> Option<String> {
    node.get(key).and_then(Value::as_str).map(str::to_owned)
}

/// Asks for `count` remarks by the variables `$r0`, `$r1`, … and for the
/// threads of the pull request `$pr`, both node IDs.
pub(crate) fn texts_query(count: usize) -> String {
    let variables: String = (0..count).map(|i| format!(", $r{i}: ID!")).collect();
    let nodes: String = (0..count)
        .map(|i| {
            format!(
                "r{i}: node(id: $r{i}) {{ ... on IssueComment {{ body url author {{ login }} }} \
                 ... on PullRequestReview {{ body url author {{ login }} comments(first:100) \
                 {{ nodes {{ id body url path line originalLine replyTo {{ id }} }} }} }} }}\n"
            )
        })
        .collect();
    format!(
        "query($pr: ID!{variables}) {{\npr: node(id: $pr) {{ ... on PullRequest {{ state \
         reviewThreads(last:100) {{ nodes {{ isResolved comments(first:1) {{ nodes {{ id }} }} }} }} }} }}\n{nodes}}}"
    )
}

/// The texts in the reply to [`texts_query`], each remark's under its ID,
/// without the comments of resolved threads. A remark that has been deleted
/// has none. `None` when the pull request is no longer open.
pub(crate) fn texts(
    reply: &Value,
    ids: &[String],
) -> Result<Option<HashMap<String, Vec<RemarkText>>>, String> {
    let data = reply.get("data").ok_or("the reply holds no data")?;
    let state = data
        .pointer("/pr/state")
        .and_then(Value::as_str)
        .ok_or("the reply does not say whether the pull request is open")?;
    if state != "OPEN" {
        return Ok(None);
    }
    let resolved: HashSet<&str> = data
        .pointer("/pr/reviewThreads/nodes")
        .and_then(Value::as_array)
        .ok_or("the reply holds no review threads")?
        .iter()
        .filter(|thread| thread.get("isResolved") == Some(&Value::Bool(true)))
        .filter_map(|thread| thread.pointer("/comments/nodes/0/id")?.as_str())
        .collect();
    let mut texts = HashMap::new();
    for (i, id) in ids.iter().enumerate() {
        let node = data
            .get(format!("r{i}"))
            .ok_or("the reply leaves a comment out")?;
        if node.is_null() {
            texts.insert(id.clone(), Vec::new());
            continue;
        }
        let author = node
            .get("author")
            .and_then(|author| text(author, "login"))
            .unwrap_or_default();
        let said = |node: &Value, place| -> Option<RemarkText> {
            let body = text(node, "body")?;
            let body = body.trim();
            (!body.is_empty()).then(|| RemarkText {
                author: author.clone(),
                url: text(node, "url").unwrap_or_default(),
                place,
                body: match body.char_indices().nth(BODY_CHARS) {
                    Some((end, _)) => format!("{}… (cut: the rest is on GitHub)", &body[..end]),
                    None => body.to_owned(),
                },
            })
        };
        if node.get("body").is_none_or(|body| !body.is_string()) {
            return Err("the reply leaves a comment's text out".into());
        }
        let inline = node
            .pointer("/comments/nodes")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter(|comment| {
                // GitHub points every reply at its thread's first comment.
                let first = comment
                    .pointer("/replyTo/id")
                    .or_else(|| comment.get("id"))
                    .and_then(Value::as_str);
                first.is_none_or(|first| !resolved.contains(first))
            })
            .filter_map(|comment| {
                let line = |key: &str| comment.get(key).and_then(Value::as_u64);
                let place = text(comment, "path")
                    .map(|path| (path, line("line").or_else(|| line("originalLine"))));
                said(comment, place)
            });
        texts.insert(
            id.clone(),
            said(node, None).into_iter().chain(inline).collect(),
        );
    }
    Ok(Some(texts))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn said(login: &str, kind: &str, association: &str) -> Value {
        json!({
            "id": format!("IC_{login}"), "createdAt": "2027-01-04T10:00:00Z",
            "viewerDidAuthor": false, "authorAssociation": association,
            "author": {"login": login, "__typename": kind},
        })
    }

    fn gave(login: &str, kind: &str, association: &str, state: &str) -> Value {
        json!({
            "id": format!("PRR_{login}"), "submittedAt": "2027-01-04T11:00:00Z", "state": state,
            "viewerDidAuthor": false, "authorAssociation": association,
            "author": {"login": login, "__typename": kind},
        })
    }

    fn who(pr: &Value) -> Vec<String> {
        remarks(pr, "cursor", &["ci-helper".into()])
            .into_iter()
            .map(|remark| remark.author)
            .collect()
    }

    /// As these services' accounts read on public pull requests: every one is
    /// a `Bot`, without the `[bot]` that REST shows.
    #[test]
    fn no_review_or_ci_service_is_a_person() {
        let comments = [
            "blacksmith-sh",
            "changeset-bot",
            "chatgpt-codex-connector",
            "claude",
            "codacy-production",
            "codecov",
            "coderabbitai",
            "cursor",
            "dependabot",
            "devin-ai-integration",
            "github-actions",
            "greptile-apps",
            "linear",
            "netlify",
            "renovate",
            "socket-security",
            "sonarqubecloud",
            "vercel",
        ];
        // Their inline comments come inside these reviews.
        let reviews = [
            "codefactor-io",
            "coderabbitai",
            "copilot-pull-request-reviewer",
            "cursor",
            "gemini-code-assist",
            "github-advanced-security",
            "graphite-app",
            "greptile-apps",
        ];
        // GitHub reports them as NONE or CONTRIBUTOR. Being a member must
        // not let one in either.
        for association in ["NONE", "CONTRIBUTOR", "MEMBER"] {
            let pr = json!({
                "said": {"nodes": comments.map(|login| said(login, "Bot", association))},
                "gave": {"nodes": reviews.map(|login| gave(login, "Bot", association, "COMMENTED"))},
            });
            assert_eq!(who(&pr), [""; 0], "{association}");
        }
    }

    #[test]
    fn a_bot_on_an_ordinary_account_is_known_by_its_login() {
        let pr = json!({"said": {"nodes": [
            said("Cursor", "User", "MEMBER"),
            said("release[bot]", "User", "MEMBER"),
            said("CI-Helper", "User", "MEMBER"),
            said("ci-helper-fan", "User", "MEMBER"),
        ]}, "gave": {"nodes": []}});
        assert_eq!(who(&pr), ["ci-helper-fan"]);
    }

    #[test]
    fn only_people_with_access_count_and_never_the_signed_in_account() {
        let mut own = said("me", "User", "OWNER");
        own["viewerDidAuthor"] = json!(true);
        let mut unknown = said("maybe-me", "User", "OWNER");
        unknown["viewerDidAuthor"] = Value::Null;
        let mut ghost = said("ghost", "User", "MEMBER");
        ghost["author"] = Value::Null;
        let mut pending = gave("drafting", "User", "MEMBER", "PENDING");
        pending["submittedAt"] = Value::Null;
        let pr = json!({
            "said": {"nodes": [
                own, unknown, ghost,
                said("owner", "User", "OWNER"),
                said("collaborator", "User", "COLLABORATOR"),
                said("contributor", "User", "CONTRIBUTOR"),
                said("first-timer", "User", "FIRST_TIME_CONTRIBUTOR"),
                said("stranger", "User", "NONE"),
            ]},
            "gave": {"nodes": [
                pending,
                gave("member", "User", "MEMBER", "CHANGES_REQUESTED"),
                gave("passer-by", "User", "NONE", "CHANGES_REQUESTED"),
            ]},
        });
        // Oldest first.
        assert_eq!(who(&pr), ["collaborator", "owner", "member"]);
        let changes: Vec<bool> = remarks(&pr, "", &[])
            .into_iter()
            .map(|remark| remark.changes_requested)
            .collect();
        assert_eq!(changes, [false, false, true]);
    }

    fn inline(id: &str, reply_to: Option<&str>, line: Option<u64>, body: &str) -> Value {
        json!({
            "id": id, "body": body, "url": format!("https://github.com/o/r/pull/7#{id}"),
            "path": "src/a.rs", "line": line, "originalLine": 40,
            "replyTo": reply_to.map(|id| json!({"id": id})),
        })
    }

    #[test]
    fn a_review_comes_with_its_open_inline_comments() {
        let ids = ["PRR_1", "PRR_2", "IC_1", "IC_gone"].map(str::to_owned);
        let author = json!({"login": "alice"});
        let mut reply = json!({"data": {
            "pr": {"state": "OPEN", "reviewThreads": {"nodes": [
                {"isResolved": false, "comments": {"nodes": [{"id": "open"}]}},
                {"isResolved": true, "comments": {"nodes": [{"id": "settled"}]}},
            ]}},
            "r0": {"body": "Two things.\n", "url": "u0", "author": author, "comments": {"nodes": [
                inline("open", None, Some(12), "Rename this."),
                inline("settled", None, Some(13), "Typo."),
                inline("old", None, None, "Why?"),
            ]}},
            // A reply to an inline comment: a review without words of its own.
            "r1": {"body": "", "url": "u1", "author": author, "comments": {"nodes": [
                inline("reply", Some("settled"), Some(13), "Thanks."),
            ]}},
            "r2": {"body": "Can this wait?", "url": "u2", "author": author},
            "r3": null,
        }});
        let found = texts(&reply, &ids).unwrap().unwrap();
        let read = |id: &str| {
            found[id]
                .iter()
                .map(|text| (text.body.as_str(), text.place.as_ref().and_then(|at| at.1)))
                .collect::<Vec<_>>()
        };
        assert_eq!(
            read("PRR_1"),
            [
                ("Two things.", None),
                ("Rename this.", Some(12)),
                ("Why?", Some(40))
            ]
        );
        assert_eq!(read("PRR_2"), []);
        assert_eq!(read("IC_1"), [("Can this wait?", None)]);
        assert_eq!(read("IC_gone"), []);

        // Without its text a comment is not one without words.
        let whole = reply.clone();
        reply["data"]["r2"].as_object_mut().unwrap().remove("body");
        assert!(texts(&reply, &ids).is_err());
        let mut unread = whole.clone();
        unread["data"]["pr"]["reviewThreads"] = Value::Null;
        assert!(texts(&unread, &ids).is_err());
        let mut merged = whole;
        merged["data"]["pr"]["state"] = json!("MERGED");
        assert_eq!(texts(&merged, &ids), Ok(None));
    }
}
