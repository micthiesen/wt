use anyhow::{Result, bail};
use clap::Args;
use std::io::IsTerminal;
use wt_app_core::{context::AppContext, editor, prompt};

#[derive(Debug, Clone, Args, Default)]
pub struct OpenArgs {
    /// Exact slug, worktree number, or case-insensitive substring; no query
    /// opens a picker.
    pub query: Option<String>,
}

pub async fn run(context: &AppContext, args: &OpenArgs) -> Result<i32> {
    let rows = context.repository.inventory(&context.cancellation).await?;
    let rows: Vec<_> = rows.iter().filter(|row| !row.is_main).collect();
    if rows.is_empty() {
        println!("No worktrees.");
        return Ok(1);
    }
    let numbers = wt_ops::commands::resolve::stored_worktree_numbers(context).await;
    let matches = if let Some(query) = &args.query {
        let numbered = wt_core::parse_worktree_number(query).and_then(|number| {
            rows.iter()
                .find(|row| numbers.get(row.target.slug()) == Some(&number))
        });
        if let Some(exact) = rows
            .iter()
            .find(|row| row.target.slug() == query)
            .or(numbered)
        {
            vec![*exact]
        } else {
            let query = query.to_lowercase();
            rows.iter()
                .copied()
                .filter(|row| row.target.slug().to_lowercase().contains(&query))
                .collect()
        }
    } else {
        rows
    };
    if matches.is_empty() {
        bail!(
            "No worktree matching: {}",
            args.query.as_deref().unwrap_or_default()
        );
    }
    let target = if args.query.is_some() && matches.len() == 1 {
        matches[0]
    } else {
        if !std::io::stdin().is_terminal() {
            eprintln!("An unambiguous slug is required in non-interactive mode.");
            return Ok(2);
        }
        let choices = matches
            .iter()
            .map(|row| {
                let slug = row.target.slug();
                wt_ops::commands::resolve::numbered_label(numbers.get(slug).copied(), slug)
            })
            .collect::<Vec<_>>();
        let Some(index) =
            prompt::pick(&choices, "Open which worktree?", &context.cancellation).await?
        else {
            return Ok(0);
        };
        matches[index]
    };
    editor::open(context, std::path::Path::new(&target.target.path)).await?;
    Ok(0)
}
