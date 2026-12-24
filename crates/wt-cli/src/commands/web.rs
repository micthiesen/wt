//! `wt web`: whether the phone page is on, and who is signed in to it.

use std::{
    io::Write,
    net::{IpAddr, Ipv4Addr, SocketAddr, UdpSocket},
    time::Duration,
};

use anyhow::{Result, bail};
use clap::{Args, Subcommand};
use wt_app_core::context::AppContext;
use wt_store::WebDevice;

use super::automations::{ago, now_ms};

#[derive(Debug, Clone, Args)]
#[command(
    args_conflicts_with_subcommands = true,
    after_help = "Off until the user configuration says:

  [web]
  enabled = true

then `wt service restart`. A phone that is signed in can make the manager run
anything on this machine, so sign in only your own, and give it a lock code.

The page is HTTPS only, with a certificate wt makes for itself. To install it
on an iPhone, put a reverse proxy with a certificate the phone trusts in front:
scheme https, to this machine's address and port 8790. Then
  - list the proxy's address in `allow`, so nothing else on the network can
    connect: allow = [\"192.168.1.10\"]
  - give the proxy wt's certificate, the file `wt web` names, so another
    machine that takes this one's address is not sent your sign-in. For nginx:
      proxy_ssl_trusted_certificate /path/to/web-cert.pem;
      proxy_ssl_name wt.local;
      proxy_ssl_verify on;"
)]
pub struct WebArgs {
    #[command(subcommand)]
    pub command: Option<WebCommand>,
}

#[derive(Debug, Clone, Subcommand)]
pub enum WebCommand {
    /// Print a code that signs one phone in. It works once, for ten minutes;
    /// a new one replaces it, and five wrong tries end it.
    Pair,
    /// Sign a phone out at once. Its messages that wt has not handed to the
    /// manager yet are not sent.
    Revoke {
        /// The phone's ID, as `wt web` lists it.
        #[arg(value_name = "ID", required_unless_present = "all")]
        id: Option<String>,
        /// Sign out every phone and end an open code.
        #[arg(long, conflicts_with = "id")]
        all: bool,
    },
}

pub async fn run(ctx: &AppContext, args: &WebArgs) -> Result<i32> {
    let out = &mut std::io::stdout();
    if !ctx.config.is_primary() {
        let name = ctx.config.primary_repo().map(|repo| repo.name.as_str());
        bail!(
            "the page shows the manager, which runs in the primary repository ({}); run this there",
            name.unwrap_or("unknown")
        );
    }
    match &args.command {
        None => show(ctx, out).await,
        Some(WebCommand::Pair) => pair(ctx, out).await,
        Some(WebCommand::Revoke { id, all }) => revoke(ctx, id.as_deref(), *all, out).await,
    }
}

async fn show(ctx: &AppContext, out: &mut impl Write) -> Result<i32> {
    let web = &ctx.config.web;
    if web.enabled {
        writeln!(out, "{}", standing(ctx).await)?;
    } else {
        writeln!(
            out,
            "The phone page is off. To turn it on, set `enabled = true` under [web] in the user configuration, then run `wt service restart`."
        )?;
    }
    let devices = ctx.database.call(|store| Ok(store.web_devices()?)).await?;
    if devices.is_empty() {
        writeln!(out, "No phone is signed in.")?;
    }
    for device in &devices {
        writeln!(out, "{}", line(device))?;
    }
    if web.enabled {
        writeln!(out, "Sign a phone in with `wt web pair`.")?;
    }
    Ok(0)
}

/// Whether the page answers, and where.
async fn standing(ctx: &AppContext) -> String {
    let web = &ctx.config.web;
    let local = if web.host.is_unspecified() {
        IpAddr::from(Ipv4Addr::LOCALHOST)
    } else {
        web.host
    };
    let answers = tokio::time::timeout(
        Duration::from_secs(1),
        tokio::net::TcpStream::connect((local, web.port)),
    )
    .await
    .is_ok_and(|connected| connected.is_ok());
    if !answers {
        return format!(
            "The phone page is on but does not answer on port {}. Run `wt service restart`; if that does not help, another program may hold the port.",
            web.port
        );
    }
    let address = if web.host.is_unspecified() {
        lan_address().unwrap_or(local)
    } else {
        web.host
    };
    let only = if web.allow.is_empty() {
        String::new()
    } else {
        let allow: Vec<_> = web.allow.iter().map(ToString::to_string).collect();
        format!(", for {} only", allow.join(", "))
    };
    format!(
        "The phone page is on at https://{}{only}.\nIts certificate, for a proxy to check: {}",
        SocketAddr::new(address, web.port),
        wt_web::certificate_file(&ctx.config.paths.state_db).display()
    )
}

/// This machine's address on its network. Connecting a UDP socket picks the
/// route and sends nothing.
fn lan_address() -> Option<IpAddr> {
    let socket = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).ok()?;
    socket.connect((Ipv4Addr::new(192, 0, 2, 1), 9)).ok()?;
    Some(socket.local_addr().ok()?.ip())
}

fn line(device: &WebDevice) -> String {
    let now = now_ms();
    format!(
        "{}  {}  signed in {} ago, last used {} ago",
        device.id,
        device.name,
        ago(now - device.paired_at),
        ago(now - device.seen_at)
    )
}

async fn pair(ctx: &AppContext, out: &mut impl Write) -> Result<i32> {
    if !ctx.config.web.enabled {
        bail!(
            "the phone page is off; set `enabled = true` under [web] in the user configuration, then run `wt service restart`"
        );
    }
    let code = wt_web::new_code()?;
    let hash = wt_web::pairing_code_hash(&code);
    let expires = now_ms() + wt_web::CODE_LIFE.as_millis() as i64;
    ctx.database
        .call(move |store| Ok(store.web_open_pairing(&hash, expires)?))
        .await?;
    writeln!(out, "{}", standing(ctx).await)?;
    writeln!(
        out,
        "\n    {code}\n\nType this code in the app on your phone within 10 minutes. It works once."
    )?;
    Ok(0)
}

async fn revoke(
    ctx: &AppContext,
    id: Option<&str>,
    all: bool,
    out: &mut impl Write,
) -> Result<i32> {
    let only = (!all).then(|| id.unwrap_or_default().to_owned());
    let gone = ctx
        .database
        .call(move |store| Ok(store.web_revoke(only.as_deref())?))
        .await?;
    if gone.is_empty() && !all {
        bail!(
            "no phone {:?} is signed in; `wt web` lists them",
            id.unwrap_or_default()
        );
    }
    for device in &gone {
        writeln!(out, "Signed out {} ({}).", device.name, device.id)?;
    }
    if gone.is_empty() {
        writeln!(out, "No phone was signed in.")?;
    }
    Ok(0)
}
