use std::ffi::OsStr;

use beadroll_store::{Endpoint, Workspace, hex_token};

use super::{Link, defining_remote, link_env};
use crate::error::Error;
use crate::link::PushUrl;

impl Link<'_> {
    pub fn publishes(ws: &Workspace, remote: &Endpoint) -> Result<Option<bool>, Error> {
        let ref_name = ws.ref_name()?;
        let settings = &ws.settings;
        let env = link_env(ws)?;
        let mut vars = env.vars().clone();
        vars.remove(OsStr::new("GIT_DIR"));
        let name = format!("bead-{}", hex_token(12));
        let listed = defining_remote(
            &env.with_vars(vars)?,
            &name,
            &remote.url,
            if remote.own_push_url {
                PushUrl::Explicit
            } else {
                PushUrl::Rewrite
            },
        )?
        .git([
            OsStr::new("ls-remote"),
            "--refs".as_ref(),
            "--".as_ref(),
            name.as_ref(),
            ref_name.as_ref(),
        ])
        .timeout(settings.net_timeout)
        .run();
        Ok(match listed {
            Ok(listed) if listed.success() => Some(!listed.stdout.is_empty()),
            Err(
                error @ (beadroll_git::Error::Cancelled | beadroll_git::Error::DeadlineExceeded),
            ) => {
                return Err(error.into());
            }
            _ => None,
        })
    }
}
