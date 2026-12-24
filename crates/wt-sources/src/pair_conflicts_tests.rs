use super::*;
use serde_json::json;
use wt_app_core::test_support::{CommandFixture, git_at as git};
use wt_board::{BoardRow, LandingKind};

/// A repository with real worktrees, `one` and `two` to begin with, whose
/// pairs are compared from facts read as the board reads them.
struct Fleet {
    fixture: CommandFixture,
    lane: Lane,
    state: Value,
}

impl Fleet {
    async fn new() -> Self {
        let fixture = CommandFixture::new().await.unwrap();
        let lines = (0..40).map(|line| format!("line {line}\n"));
        let main = &fixture.ctx.config.paths.main_clone;
        std::fs::write(main.join("shared.txt"), lines.collect::<String>()).unwrap();
        git(main, &["add", "shared.txt"]);
        git(main, &["commit", "-qm", "shared file"]);
        let fleet = Self {
            fixture,
            lane: Lane::default(),
            state: json!({"slugs": {}}),
        };
        for slug in ["one", "two"] {
            git(&fleet.path(slug), &["reset", "-q", "--hard", "main"]);
        }
        fleet
    }

    fn main(&self) -> PathBuf {
        self.fixture.ctx.config.paths.main_clone.clone()
    }

    fn path(&self, slug: &str) -> PathBuf {
        self.fixture.ctx.config.paths.worktree_root.join(slug)
    }

    fn add(&mut self, slug: &str, base: &str) {
        let path = self.path(slug);
        let branch = format!("feature/{slug}");
        let args = [
            "worktree",
            "add",
            "-q",
            "-b",
            &branch,
            path.to_str().unwrap(),
            base,
        ];
        git(&self.main(), &args);
        self.state["slugs"][slug]["baseBranch"] = json!(base);
    }

    /// Commit `content` as `file`, in a worktree or the main clone.
    fn commit(&self, at: &Path, file: &str, content: &str) {
        let to = at.join(file);
        std::fs::create_dir_all(to.parent().unwrap()).unwrap();
        std::fs::write(to, content).unwrap();
        git(at, &["add", file]);
        git(at, &["commit", "-qm", file]);
    }

    /// Commit a change to one line of the shared file.
    fn edit(&self, at: &Path, line: usize, text: &str) {
        let shared = std::fs::read_to_string(at.join("shared.txt")).unwrap();
        let mut lines = shared.lines().map(str::to_owned).collect::<Vec<_>>();
        lines[line] = text.to_owned();
        self.commit(at, "shared.txt", &(lines.join("\n") + "\n"));
    }

    async fn facts(&self) -> PresentationMap {
        crate::git_presentation::read_facts(&self.fixture.ctx, &self.state).await
    }

    async fn compare_facts(&mut self, facts: &PresentationMap) -> PairConflicts {
        let cancel = CancellationToken::new();
        self.lane
            .compare(&self.fixture.ctx, facts, &self.state, now_ms(), &cancel)
            .await
    }

    /// Each conflicting pair as `one two: files`.
    async fn compare(&mut self) -> Vec<String> {
        let facts = self.facts().await;
        said(&self.compare_facts(&facts).await)
    }
}

fn heads(facts: &PresentationMap) -> BTreeMap<String, Option<String>> {
    let head = |(key, fact): (&String, &GitFact)| (key.clone(), fact.identity.head.clone());
    facts.iter().map(head).collect()
}

fn now_ms() -> u64 {
    wt_app_core::feeds::epoch_ms()
}

fn said(conflicts: &PairConflicts) -> Vec<String> {
    conflicts
        .pairs
        .iter()
        .map(|pair| {
            let [one, two] = &pair.sides;
            format!("{} {}: {}", one.key, two.key, pair.files.join(" "))
        })
        .collect()
}

const NONE: [&str; 0] = [];

#[tokio::test]
async fn a_conflict_shows_until_the_commits_stop_conflicting() {
    let mut fleet = Fleet::new().await;
    fleet.edit(&fleet.path("one"), 5, "one's");
    fleet.edit(&fleet.path("two"), 5, "two's");
    assert_eq!(fleet.compare().await, ["one two: shared.txt"]);
    assert_eq!(fleet.lane.merges, 1);

    // The same commits, and a base that moved under them, merge nothing.
    let main = fleet.main();
    fleet.commit(&main, "unrelated.txt", "trunk moved\n");
    assert_eq!(fleet.compare().await, ["one two: shared.txt"]);
    assert_eq!(fleet.lane.merges, 1);

    // Uncommitted work is not looked at; the commit that settles it is.
    fleet.edit(&fleet.path("two"), 5, "one's");
    assert_eq!(fleet.compare().await, NONE);
    assert_eq!(fleet.lane.merges, 2);
}

/// `git merge-tree --quiet` calls this merge clean, in Git 2.55. The check
/// leaves nothing behind in the repository.
#[tokio::test]
async fn a_clean_merge_in_another_directory_does_not_hide_a_conflict() {
    let mut fleet = Fleet::new().await;
    let lines = |changed: usize, text: &str| {
        (0..40)
            .map(|at| if at == changed { text.to_owned() } else { at.to_string() } + "\n")
            .collect::<String>()
    };
    let main = fleet.main();
    for file in ["a/same.txt", "b/apart.txt"] {
        fleet.commit(&main, file, &lines(40, ""));
    }
    for (slug, line) in [("one", 5), ("two", 30)] {
        let path = fleet.path(slug);
        git(&path, &["reset", "-q", "--hard", "main"]);
        fleet.commit(&path, "a/same.txt", &lines(5, slug));
        fleet.commit(&path, "b/apart.txt", &lines(line, slug));
    }
    let before = git(&main, &["count-objects"]);
    assert_eq!(fleet.compare().await, ["one two: a/same.txt"]);
    assert_eq!(git(&main, &["count-objects"]), before);
}

/// A partial clone keeps the files a merge had to fetch.
#[tokio::test]
async fn a_partial_clone_fetches_for_a_merge_once() {
    let fleet = Fleet::new().await;
    fleet.edit(&fleet.path("one"), 5, "one's");
    fleet.edit(&fleet.path("two"), 5, "two's");
    let main = fleet.main();
    git(&main, &["config", "uploadpack.allowFilter", "true"]);
    git(&main, &["config", "uploadpack.allowAnySHA1InWant", "true"]);
    let clone = fleet.path("partial");
    let from = format!("file://{}", main.display());
    let to = clone.to_str().unwrap();
    let args = [
        "clone",
        "-q",
        "--no-checkout",
        "--filter=blob:none",
        &from,
        to,
    ];
    git(&main, &args);
    let (ours, theirs) = ("origin/feature/one", "origin/feature/two");
    let ctx = &fleet.fixture.ctx;
    let cancel = CancellationToken::new();
    let packs = || {
        std::fs::read_dir(clone.join(".git/objects/pack"))
            .unwrap()
            .count()
    };
    let mut after = Vec::new();
    for _ in 0..2 {
        assert_eq!(
            merge_conflicts(ctx, &clone, ours, theirs, TIMEOUT, &cancel).await,
            ConflictProbe::Settled(Some(vec!["shared.txt".into()]))
        );
        after.push(packs());
    }
    assert_eq!(after[0], after[1]);
}

#[tokio::test]
async fn a_new_commit_compares_only_its_own_row_again() {
    let mut fleet = Fleet::new().await;
    for (line, slug) in ["one", "two", "three", "four"].into_iter().enumerate() {
        if line > 1 {
            fleet.add(slug, "main");
        }
        fleet.edit(&fleet.path(slug), line * 10, slug);
    }
    assert_eq!(fleet.compare().await, NONE);
    assert_eq!(fleet.lane.merges, 6);
    fleet.edit(&fleet.path("four"), 0, "four's");
    assert_eq!(fleet.compare().await, ["four one: shared.txt"]);
    assert_eq!(fleet.lane.merges, 9);
    assert_eq!(fleet.lane.merged.len(), 6, "old commits are forgotten");
}

#[tokio::test]
async fn rows_that_change_no_file_in_common_are_never_merged() {
    let mut fleet = Fleet::new().await;
    fleet.commit(&fleet.path("one"), "one.txt", "one\n");
    fleet.commit(&fleet.path("two"), "two.txt", "two\n");
    assert_eq!(fleet.compare().await, NONE);
    assert_eq!(fleet.lane.merges, 0);
}

/// Git follows a rename, so an edit under the old name is compared with it.
#[tokio::test]
async fn an_edit_conflicts_with_a_rename_that_also_edits() {
    let mut fleet = Fleet::new().await;
    fleet.edit(&fleet.path("one"), 5, "one's");
    git(&fleet.path("one"), &["mv", "shared.txt", "moved.txt"]);
    git(&fleet.path("one"), &["commit", "-qm", "rename"]);
    fleet.edit(&fleet.path("two"), 5, "two's");
    assert_eq!(fleet.compare().await, ["one two: moved.txt"]);
}

#[tokio::test]
async fn a_stack_is_not_warned_about_itself_nor_for_its_parent() {
    let mut fleet = Fleet::new().await;
    fleet.edit(&fleet.path("one"), 5, "one's");
    fleet.add("child", "feature/one");
    // The parent moved on after the child forked, on the line it changed.
    fleet.edit(&fleet.path("child"), 5, "child's");
    fleet.edit(&fleet.path("one"), 5, "one's again");
    assert_eq!(fleet.compare().await, NONE);

    // `two` conflicts with the parent. The child carries the same lines and
    // touched the same file, and says nothing about them.
    fleet.edit(&fleet.path("two"), 5, "two's");
    assert_eq!(fleet.compare().await, ["one two: shared.txt"]);

    // What the child alone changed is its own conflict.
    fleet.commit(&fleet.path("child"), "own.txt", "child\n");
    fleet.commit(&fleet.path("two"), "own.txt", "two\n");
    assert_eq!(
        fleet.compare().await,
        ["child two: own.txt", "one two: shared.txt"]
    );
}

/// The child's own base is its parent, so nothing says that the child will
/// conflict with trunk. `two` only carries that trunk commit.
#[tokio::test]
async fn a_trunk_commit_one_side_carries_is_not_that_sides_conflict() {
    let mut fleet = Fleet::new().await;
    fleet.commit(&fleet.path("one"), "parent.txt", "one\n");
    fleet.add("child", "feature/one");
    fleet.edit(&fleet.path("child"), 5, "child's");
    fleet.edit(&fleet.main(), 5, "trunk's");
    git(&fleet.path("two"), &["reset", "-q", "--hard", "main"]);
    fleet.edit(&fleet.path("two"), 30, "two's");
    assert_eq!(fleet.compare().await, NONE);
    assert_eq!(fleet.lane.merges, 1);
}

/// Until it is restacked, a child still holds the commits its parent landed
/// as one squash commit, whether or not the parent's worktree is there.
#[tokio::test]
async fn a_landed_parents_commits_are_not_the_childs() {
    let mut fleet = Fleet::new().await;
    fleet.edit(&fleet.path("one"), 5, "one's");
    fleet.add("child", "feature/one");
    let fork = git(&fleet.path("one"), &["rev-parse", "HEAD"]);
    fleet.state["slugs"]["child"]["baseSha"] = json!(fork.trim());
    fleet.edit(&fleet.path("child"), 20, "child's");
    // Another parent commit, or the squash would be `one`'s commit itself.
    fleet.commit(&fleet.main(), "unrelated.txt", "trunk moved\n");
    fleet.edit(&fleet.main(), 5, "one's");
    git(&fleet.path("two"), &["reset", "-q", "--hard", "main"]);
    fleet.edit(&fleet.path("two"), 5, "two's");
    fleet.edit(&fleet.path("two"), 35, "two's");
    let mut facts = fleet.facts().await;
    facts.get_mut("one").unwrap().presentation.landed_on = Some(LandingKind::Base);
    assert_eq!(said(&fleet.compare_facts(&facts).await), NONE);

    let main = fleet.main();
    let one = fleet.path("one");
    git(&main, &["worktree", "remove", one.to_str().unwrap()]);
    fleet.state["slugs"]["child"]["baseBranch"] = json!("main");
    let mut facts = fleet.facts().await;
    let child = facts.get_mut("child").unwrap();
    // The base check has its own answer to this history.
    child.presentation.base_conflicts = Some(Vec::new());
    assert_eq!(said(&fleet.compare_facts(&facts).await), NONE);

    // Its own line 35 conflicts in the file the parent's line does: that is
    // not told apart, and not called none.
    fleet.edit(&fleet.path("child"), 35, "child's");
    let mut facts = fleet.facts().await;
    let child = facts.get_mut("child").unwrap();
    child.presentation.base_conflicts = Some(Vec::new());
    let compared = fleet.compare_facts(&facts).await;
    assert_eq!(said(&compared), NONE);
    assert_eq!(compared.of("child", &heads(&facts)), None);

    fleet.commit(&fleet.path("child"), "own.txt", "child\n");
    fleet.commit(&fleet.path("two"), "own.txt", "two\n");
    let mut facts = fleet.facts().await;
    let child = facts.get_mut("child").unwrap();
    child.presentation.base_conflicts = Some(Vec::new());
    assert_eq!(
        said(&fleet.compare_facts(&facts).await),
        ["child two: own.txt"]
    );
}

#[tokio::test]
async fn files_that_conflict_with_the_base_are_left_to_that_warning() {
    let mut fleet = Fleet::new().await;
    fleet.edit(&fleet.path("one"), 5, "one's");
    fleet.edit(&fleet.path("two"), 5, "two's");
    fleet.edit(&fleet.main(), 5, "trunk's");
    assert_eq!(fleet.compare().await, NONE);
    fleet.commit(&fleet.path("one"), "new.txt", "one\n");
    fleet.commit(&fleet.path("two"), "new.txt", "two\n");
    assert_eq!(fleet.compare().await, ["one two: new.txt"]);
}

#[tokio::test]
async fn regenerated_files_are_no_conflict() {
    let mut fleet = Fleet::new().await;
    let main = fleet.main();
    fleet.commit(&main, ".gitattributes", "*.gen.rs linguist-generated\n");
    for slug in ["one", "two"] {
        let path = fleet.path(slug);
        git(&path, &["reset", "-q", "--hard", "main"]);
        fleet.commit(&path, "Cargo.lock", slug);
        fleet.commit(&path, "schema.gen.rs", slug);
    }
    assert_eq!(fleet.compare().await, NONE);
    for slug in ["one", "two"] {
        fleet.commit(&fleet.path(slug), "written.rs", slug);
    }
    assert_eq!(fleet.compare().await, ["one two: written.rs"]);
}

#[tokio::test]
async fn rows_that_land_on_different_branches_are_not_compared() {
    let mut fleet = Fleet::new().await;
    fleet.edit(&fleet.path("one"), 5, "one's");
    git(&fleet.main(), &["branch", "release", "main"]);
    fleet.add("hotfix", "release");
    fleet.edit(&fleet.path("hotfix"), 5, "hotfix");
    assert_eq!(fleet.compare().await, NONE);
    assert_eq!(fleet.lane.merges, 0);

    // A worktree on the release branch does not make it a stack parent.
    let config = Arc::make_mut(&mut fleet.fixture.ctx.config);
    config.branch.keep_fresh = vec!["origin/release".into()];
    let path = fleet.path("release");
    git(
        &fleet.main(),
        &["worktree", "add", "-q", path.to_str().unwrap(), "release"],
    );
    fleet.commit(&path, "release.txt", "release\n");
    assert_eq!(fleet.compare().await, NONE);
}

#[tokio::test]
async fn only_rows_still_heading_for_a_merge_are_compared() {
    let mut fleet = Fleet::new().await;
    fleet.edit(&fleet.path("one"), 5, "one's");
    fleet.edit(&fleet.path("two"), 5, "two's");
    let facts = fleet.facts().await;
    let conflict = ["one two: shared.txt"];
    assert_eq!(said(&fleet.compare_facts(&facts).await), conflict);

    // Dropped work is known to conflict with nobody; work set aside is not.
    for (put_away, none) in [
        (json!({"later": true}), None),
        (json!({"work": {"state": "dropped"}}), Some(Vec::new())),
    ] {
        fleet.state["slugs"]["two"] = put_away;
        let compared = fleet.compare_facts(&facts).await;
        assert_eq!(said(&compared), NONE);
        assert_eq!(compared.of("two", &heads(&facts)), none);
        assert_eq!(compared.of("one", &heads(&facts)), Some(Vec::new()));
    }
    fleet.state["slugs"]["two"] = json!({"work": {"state": "ready"}});
    assert_eq!(said(&fleet.compare_facts(&facts).await), conflict);

    let mut changed = facts.clone();
    let two = |facts: &mut PresentationMap, change: &dyn Fn(&mut GitFact)| {
        change(facts.get_mut("two").unwrap());
    };
    two(&mut changed, &|two| {
        two.presentation.landed_on = Some(LandingKind::Base)
    });
    assert_eq!(said(&fleet.compare_facts(&changed).await), NONE);

    // Untouched for weeks, unless its pull request is still open.
    let mut idle = facts.clone();
    two(&mut idle, &|two| two.presentation.last_commit_ms = Some(1));
    assert_eq!(said(&fleet.compare_facts(&idle).await), NONE);
    let pr = |state: &str| {
        serde_json::from_value(json!({
            "number": 1, "title": "", "head_oid": null, "state": state,
            "base": "main", "merge_oid": null
        }))
        .unwrap()
    };
    two(&mut idle, &|two| two.identity.pr = pr("CLOSED"));
    assert_eq!(said(&fleet.compare_facts(&idle).await), NONE);
    two(&mut idle, &|two| two.identity.pr = pr("OPEN"));
    assert_eq!(said(&fleet.compare_facts(&idle).await), conflict);

    // Mid-rebase nothing can be told, of the other side either. Stopped on
    // its first commit, HEAD is still the base's.
    for ahead in [0, 1] {
        let mut changed = facts.clone();
        two(&mut changed, &|two| {
            two.presentation.rebasing = true;
            two.presentation.base_ahead = Some(ahead);
        });
        let compared = fleet.compare_facts(&changed).await;
        assert_eq!(said(&compared), NONE);
        for slug in ["one", "two"] {
            assert_eq!(compared.of(slug, &heads(&changed)), None);
        }
    }

    // A worktree with no commits of its own.
    git(&fleet.path("two"), &["reset", "-q", "--hard", "main"]);
    assert_eq!(fleet.compare().await, NONE);
}

#[tokio::test]
async fn a_failed_pair_is_unknown_and_left_alone_for_a_while() {
    let mut fleet = Fleet::new().await;
    fleet.edit(&fleet.path("one"), 5, "one's");
    fleet.edit(&fleet.path("two"), 5, "two's");
    let mut facts = fleet.facts().await;
    // A commit that is gone, as after a rebase and a prune mid-pass.
    facts.get_mut("two").unwrap().identity.head = Some("1".repeat(40));
    let compared = fleet.compare_facts(&facts).await;
    assert_eq!(said(&compared), NONE);
    for slug in ["one", "two"] {
        assert_eq!(compared.of(slug, &heads(&facts)), None);
    }
    let retry_at = fleet.lane.retry_at().unwrap();
    fleet.compare_facts(&facts).await;
    assert_eq!(fleet.lane.retry_at(), Some(retry_at), "not read again");
    // Nor kept waiting for once no pair needs it.
    let mut alone = facts.clone();
    alone.remove("one");
    fleet.compare_facts(&alone).await;
    assert_eq!(fleet.lane.retry_at(), None);
    // The next commit is another pair.
    assert_eq!(fleet.compare().await, ["one two: shared.txt"]);
    assert_eq!(fleet.lane.retry_at(), None);
}

/// One merge that times out says the others will: the lane stops there, and
/// starts again only after its rest.
#[tokio::test(start_paused = true)]
async fn a_timeout_rests_the_whole_lane() {
    let wanted = || (0..10).map(|at| (at, ())).collect::<Vec<(u32, ())>>();
    let reads = std::cell::Cell::new(0);
    let slow = |_: u32, (): ()| {
        reads.set(reads.get() + 1);
        async {
            tokio::time::sleep(TIMEOUT).await;
            Err::<(), _>(Unread::Anywhere)
        }
    };
    let cancel = CancellationToken::new();
    let mut resting = None;
    let mut kept = HashMap::new();
    let first = read_each(wanted(), &kept, &mut resting, &cancel, slow).await;
    assert_eq!(first.len(), 1);
    assert!(resting.is_some());
    kept.extend(first);
    let made = reads.get();
    assert!(
        read_each(wanted(), &kept, &mut resting, &cancel, slow)
            .await
            .is_empty()
    );
    assert_eq!(reads.get(), made);
    tokio::time::advance(RETRY_AFTER).await;
    // The slow one waits longer, so it cannot hold up the rest each time.
    let fast = |_: u32, (): ()| async { Ok::<(), Unread>(()) };
    assert_eq!(
        read_each(wanted(), &kept, &mut resting, &cancel, fast)
            .await
            .len(),
        9
    );
    assert_eq!(resting, None);
}

#[test]
fn a_cycle_of_recorded_bases_ends() {
    let fact = |branch: &str, base: &str| {
        serde_json::from_value::<GitFact>(json!({
            "identity": {"path": "", "branch": branch, "head": null,
                "base_branch": base, "base_sha": null, "pr": null},
            "presentation": {}
        }))
        .unwrap()
    };
    let facts = PresentationMap::from([
        ("a".to_owned(), fact("x/a", "x/b")),
        ("b".to_owned(), fact("x/b", "x/a")),
        ("c".to_owned(), fact("x/c", "origin/main")),
    ]);
    let landing = BTreeSet::from(["main"]);
    assert_eq!(ancestry("a", &facts, &landing), (vec!["b"], "x/a"));
    assert_eq!(ancestry("c", &facts, &landing), (Vec::new(), "main"));
    assert!(pairs(&["a", "b", "c"], &facts, &landing).is_empty());
}

fn found() -> PairConflicts {
    let side = |slug: &str| Side {
        key: slug.into(),
        branch: format!("feature/{slug}"),
        head: format!("{slug}-head"),
    };
    PairConflicts {
        rows: ["one", "two", "three"]
            .map(|slug| {
                let head = format!("{slug}-head");
                let complete = true;
                (slug.to_owned(), Judged { head, complete })
            })
            .into(),
        pairs: vec![PairConflict {
            sides: [side("one"), side("two")],
            files: vec!["src/a.rs".into()],
            file_count: 1,
        }],
    }
}

/// A command answers only for the commits that were compared.
#[test]
fn a_recorded_answer_holds_for_its_own_heads() {
    let found = found();
    let heads = |one: &str, two: &str| {
        BTreeMap::from([("one", one), ("two", two), ("three", "three-head")])
            .into_iter()
            .map(|(key, head)| (key.to_owned(), Some(head.to_owned())))
            .collect::<BTreeMap<_, _>>()
    };
    let now = heads("one-head", "two-head");
    assert_eq!(
        found.of("two", &now).unwrap(),
        [Conflict {
            key: "one",
            files: &["src/a.rs".into()],
            file_count: 1
        }]
    );
    assert_eq!(found.of("three", &now), Some(Vec::new()));
    assert_eq!(found.of("one", &heads("moved", "two-head")), None);
    // `one` conflicted with `two`, which has moved: not known, not none.
    assert_eq!(found.of("one", &heads("one-head", "moved")), None);
    assert_eq!(found.of("three", &heads("one-head", "moved")), None);
    assert_eq!(found.of("new", &now), None);
}

#[test]
fn the_board_names_each_side_while_both_are_there() {
    let row = |slug: &str| BoardRow {
        key: slug.into(),
        slug: slug.into(),
        branch: format!("feature/{slug}"),
        ..BoardRow::default()
    };
    let shown = |change: &dyn Fn(&mut BoardRow)| {
        let mut board = Board {
            rows: vec![row("one"), row("two"), row("three")],
            ..Board::default()
        };
        change(&mut board.rows[1]);
        let base = SourceSnapshot::test_live(Some(board), SourceState::Ready, Domain::Git);
        let conflicts =
            SourceSnapshot::test_live(Some(found()), SourceState::Ready, Domain::Presentation);
        let board = compose(base, &conflicts);
        board
            .data()
            .unwrap()
            .rows
            .iter()
            .map(|row| {
                row.pair_conflicts
                    .iter()
                    .map(|other| other.slug.clone())
                    .collect::<Vec<_>>()
                    .join(" ")
            })
            .collect::<Vec<_>>()
    };
    assert_eq!(shown(&|_| {}), ["two", "one", ""]);
    // A commit not compared yet keeps the last answer on screen.
    assert_eq!(
        shown(&|row| row.git.head_sha = Some("moved".into())),
        ["two", "one", ""]
    );
    let gone: [&dyn Fn(&mut BoardRow); 5] = [
        &|row| row.key = "another".into(),
        &|row| row.branch = "feature/next".into(),
        &|row| row.git.landed_on = Some(LandingKind::Base),
        &|row| row.git.rebasing = true,
        &|row| row.removal = Some(Default::default()),
    ];
    for change in gone {
        assert_eq!(shown(change), ["", "", ""]);
    }
}

/// After a restart the saved pairs hold only for the commits they were found
/// on, and do not make live rows look cached.
#[test]
fn a_restored_answer_shows_on_its_own_commits_only() {
    let board = |two_head: &str| Board {
        rows: [("one", "one-head"), ("two", two_head)]
            .map(|(slug, head)| {
                let mut row = BoardRow {
                    key: slug.into(),
                    slug: slug.into(),
                    branch: format!("feature/{slug}"),
                    ..BoardRow::default()
                };
                row.git.head_sha = Some(head.into());
                row
            })
            .into(),
        ..Board::default()
    };
    let shown = |two_head: &str, restored: bool| views(&board(two_head), &found(), restored).len();
    assert_eq!(shown("two-head", true), 2);
    assert_eq!(shown("moved", true), 0);
    assert_eq!(shown("moved", false), 2);
}

#[tokio::test(start_paused = true)]
async fn pair_conflicts_meet_the_persisted_source_contract() {
    wt_runtime::conformance::persisted_source(SOURCE, Domain::Presentation, found()).await;
}
