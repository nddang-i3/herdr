use clap::{Arg, Command, ValueHint};

use super::projection::{self, ParseError};
use crate::api::schema::{Method, PreviewOpenParams, Request};

pub(super) fn command() -> Command {
    Command::new("preview")
        .about("Preview an image or video in a popup (Esc or q to close)")
        .after_help(
            "Requires mpv with Kitty output on the server and a Kitty graphics terminal. \
             With --machine, use an absolute path on the remote machine.",
        )
        .arg(
            Arg::new("file")
                .value_name("FILE")
                .required(true)
                .value_hint(ValueHint::FilePath),
        )
}

pub(super) fn request(args: &[String]) -> Result<Request, ParseError> {
    projection::parse(command().bin_name("herdr preview"), args, |matches| {
        let file = matches
            .get_one::<String>("file")
            .ok_or_else(|| ParseError::Usage("expected a file".into()))?;
        let path = if super::target::is_remote() {
            // Only the server knows the remote platform's path syntax.
            file.clone()
        } else {
            std::path::absolute(file)?
                .into_os_string()
                .into_string()
                .map_err(|_| ParseError::Usage("preview path must be UTF-8".into()))?
        };
        Ok(Request {
            id: "cli:preview".into(),
            method: Method::PreviewOpen(PreviewOpenParams { path }),
        })
    })
}
