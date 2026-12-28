use std::path::Path;

use super::responses::{encode_error, encode_success};
use crate::api::schema::{PreviewOpenParams, ResponseResult};
use crate::app::{popup::PopupGeometry, App};
use crate::popup_size::PopupSize;

// Keep the file in a single argv slot. In particular, never type a command into
// the user's shell. The player runs on the server, including for SSH sessions.
fn player_argv(path: String) -> Vec<String> {
    [
        "mpv",
        "--no-config",
        "--no-load-scripts",
        "--no-access-references",
        "--no-audio",
        "--no-sub-auto",
        "--really-quiet",
        "--vo=kitty",
        "--image-display-duration=inf",
        "--keep-open=yes",
        "--input-conf=memory://ESC quit",
        "--",
    ]
    .into_iter()
    .map(String::from)
    .chain([path])
    .collect()
}

impl App {
    pub(super) fn handle_preview_open(&mut self, id: String, params: PreviewOpenParams) -> String {
        if self.state.popup_pane.is_some() {
            return encode_error(id, "popup_already_open", "close the existing popup first");
        }
        if !self.state.kitty_graphics_enabled {
            return encode_error(
                id,
                "graphics_disabled",
                "enable terminal.kitty_graphics on the server to preview media",
            );
        }
        let path = Path::new(&params.path);
        if !path.is_absolute() {
            return encode_error(
                id,
                "invalid_path",
                "preview requires an absolute path on the server",
            );
        }
        if !path.is_file() {
            return encode_error(
                id,
                "invalid_path",
                "preview requires an existing regular file on the server",
            );
        }
        let geometry = PopupGeometry {
            width: Some(PopupSize::Percent(90)),
            height: Some(PopupSize::Percent(90)),
        };
        if let Err(err) =
            self.spawn_popup_argv_command(&player_argv(params.path), None, Vec::new(), geometry)
        {
            if !crate::integration::command_available("mpv") {
                return encode_error(
                    id,
                    "player_not_found",
                    "Install mpv on the server and make sure mpv --vo=help lists kitty.",
                );
            }
            return encode_error(id, "preview_failed", err.to_string());
        }
        if let Some(terminal) = self
            .state
            .popup_pane
            .as_ref()
            .and_then(|popup| self.state.terminals.get_mut(&popup.terminal_id))
        {
            terminal.set_manual_label("Preview · Esc to close".into());
        }
        encode_success(id, ResponseResult::Ok {})
    }
}
