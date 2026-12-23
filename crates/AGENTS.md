# Rust implementation

Use the parent instructions for behavioral contracts. Rust uses explicit
ownership, typed errors, Tokio tasks, and scoped resources.

- Keep domain transforms pure. Pass configuration, clocks, repository identity,
  and external adapters explicitly; never read global configuration at import or
  static initialization time.
- UI input and rendering must not do disk I/O, database work, process spawning,
  network requests, directory walks, or unbounded parsing. Render visible data
  from prepared snapshots. Avoid continuously drawing an idle screen.
- Menus are part of rendering: build them from the board through
  `UiAction::menu`. Data a menu lacks is published by a source, not fetched
  when the key is pressed. Commits carry what the menu showed, and hosts
  refuse stale ones (see the parent contracts).
- Bound queues and concurrent work. Coalesce replaceable snapshots and duplicate
  refresh requests, but never silently discard accepted commands or durable
  writes. Obsolete background results cannot overwrite newer state.
- Every long-running task and process has an owner and cancellation/shutdown
  behavior. Dropping a future alone is not proof that its child exited. Preserve
  locks until required cleanup and durable writes have completed.
- Preserve existing configuration, JSON protocols, database contents, and session
  identities. Retain unknown durable fields on read/modify/write. Separate
  disposable cache loss from durable-state failure.
- Use typed expected errors; add context at process/application boundaries.
  Do not hide errors with default values that imply healthy or absent state.
- Keep public APIs narrow, modules focused, and workspace dependencies centralized.
  Do not introduce abstractions without a concrete caller or test seam.
- Test changes using isolated directories, databases, sockets, and tmux servers.
  Never point destructive fixtures at a user's live repository or state.
- A fixture never copies or renames a system tool to fake another program: some
  dispatch on their own name and stop working after a system update. Link the
  test binary under that name and re-run it as an ignored helper test.
