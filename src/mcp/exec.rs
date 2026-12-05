//! The MCP tools, run on the editor's UI thread (see mod.rs). Each returns a
//! result at once or an operation the editor polls every frame.

use std::path::{Path, PathBuf};

use rbx_dom_weak::types::{Ref, Variant};
use rbx_dom_weak::{ustr, InstanceBuilder};
use rustudio_core::time::{Duration, Instant};
use rustudio_engine::runtime::Side;
use serde_json::{json, Value as J};

use super::server::ToolResult;
#[cfg(not(target_arch = "wasm32"))]
use super::{project_apply, sessions, BatchUploadEntry, BatchUploadOutcome, UploadMeta};
use super::{tree, Op, ProfileGuard, Step};
use crate::app::Editor;

type R<T> = Result<T, String>;
/// Resolved property values, and a new Name when one was given.
type Props = (Vec<(String, Variant)>, Option<String>);

fn s<'a>(a: &'a J, k: &str) -> Option<&'a str> {
    a.get(k).and_then(|v| v.as_str())
}

fn req<'a>(a: &'a J, k: &str) -> R<&'a str> {
    s(a, k).ok_or_else(|| format!("missing \"{k}\" (a string)"))
}

fn num(a: &J, k: &str) -> Option<f64> {
    a.get(k).and_then(|v| v.as_f64())
}

fn flag(a: &J, k: &str, d: bool) -> bool {
    a.get(k).and_then(|v| v.as_bool()).unwrap_or(d)
}

fn path_arg(a: &J, k: &str) -> R<PathBuf> {
    let raw = req(a, k)?;
    let p = if let Some(rest) = raw.strip_prefix("~/").or_else(|| raw.strip_prefix("~\\")) {
        let home = dirs::home_dir().ok_or("cannot resolve home directory for ~/ path")?;
        home.join(rest)
    } else {
        PathBuf::from(raw)
    };
    if !p.is_absolute() {
        return Err(format!("\"{k}\" must be an absolute path (or ~/...; rustudio's working folder isn't the agent's)"));
    }
    Ok(p)
}

/// Base64 (standard alphabet, padded).
pub fn base64(bytes: &[u8]) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for c in bytes.chunks(3) {
        let n = (c[0] as u32) << 16 | (*c.get(1).unwrap_or(&0) as u32) << 8 | *c.get(2).unwrap_or(&0) as u32;
        out.push(T[(n >> 18) as usize & 63] as char);
        out.push(T[(n >> 12) as usize & 63] as char);
        out.push(if c.len() > 1 { T[(n >> 6) as usize & 63] as char } else { '=' });
        out.push(if c.len() > 2 { T[n as usize & 63] as char } else { '=' });
    }
    out
}

fn class_exists(class: &str) -> bool {
    rustudio_core::doc::db().classes.contains_key(class)
}

impl Editor {
    pub(crate) fn mcp_call(&mut self, tool: &str, a: &J) -> Step {
        let r: R<Step> = match tool {
            "session_info" => Ok(self.mcp_session_info().into()),
            "get_tree" => self.mcp_get_tree(a).map(Into::into),
            "get_properties" => self.mcp_get_properties(a).map(Into::into),
            "get_source" => self.mcp_get_source(a).map(Into::into),
            "grep_scripts" => self.mcp_grep(a).map(Into::into),
            "read_output" => Ok(self.mcp_read_output(a).into()),
            "screenshot" => Ok(Step::Wait(
                Op::Shot {
                    save: s(a, "path").map(PathBuf::from),
                    requested: false,
                    settled: false,
                    asked: Instant::now(),
                    #[cfg(target_arch = "wasm32")]
                    readback: None,
                },
                Duration::from_secs(40),
            )),
            #[cfg(not(target_arch = "wasm32"))]
            "list_plugins" => Ok(ToolResult::json(&self.plugins.result_json()).into()),
            "team_create_status" => Ok(ToolResult::json(&self.mcp_live_status()).into()),
            "capture_profile" => self.mcp_capture_profile(a),
            #[cfg(not(target_arch = "wasm32"))]
            "profile_diff" => self.mcp_profile_diff(a).map(Into::into),
            "run_luau" => self.mcp_run_luau(a),
            "set_properties" => self.mcp_writable().and_then(|_| self.mcp_set_properties(a)).map(Into::into),
            "set_source" => self.mcp_writable().and_then(|_| self.mcp_set_source(a)).map(Into::into),
            "create_instance" => self.mcp_writable().and_then(|_| self.mcp_create(a)).map(Into::into),
            "clone_instance" => self.mcp_writable().and_then(|_| self.mcp_clone(a)).map(Into::into),
            "delete_instances" => self.mcp_writable().and_then(|_| self.mcp_delete(a)).map(Into::into),
            "move_instance" => self.mcp_writable().and_then(|_| self.mcp_move(a)).map(Into::into),
            #[cfg(not(target_arch = "wasm32"))]
            "insert_model" => self.mcp_writable().and_then(|_| self.mcp_insert_model(a)).map(Into::into),
            #[cfg(not(target_arch = "wasm32"))]
            "apply_project" => self.mcp_apply_project(a).map(Into::into),
            "undo" | "redo" => self.mcp_writable().and_then(|_| self.mcp_undo(tool == "undo")).map(Into::into),
            #[cfg(not(target_arch = "wasm32"))]
            "load_plugin" | "reload_plugin" | "unload_plugin" => self.mcp_plugin(tool, a).map(Into::into),
            "ui_action" => self.mcp_ui_action(a).map(Into::into),
            "play" => self.mcp_play(a),
            "stop" => self.mcp_stop(),
            #[cfg(not(target_arch = "wasm32"))]
            "send_input" => self.mcp_send_input(a),
            "set_camera" => self.mcp_set_camera(a).map(Into::into),
            #[cfg(not(target_arch = "wasm32"))]
            "open_place" => self.mcp_open_place(a),
            "open_roblox_place" => self.mcp_open_roblox(a),
            "join_team_create" => self.mcp_join(a),
            #[cfg(not(target_arch = "wasm32"))]
            "save_place" => self.mcp_save_place(a).map(Into::into),
            #[cfg(not(target_arch = "wasm32"))]
            "upload_asset" => self.mcp_upload_asset(a),
            #[cfg(not(target_arch = "wasm32"))]
            "upload_assets" => self.mcp_upload_assets(a),
            "team_create_commit_drafts" => self.mcp_drafts(a, true).map(Into::into),
            "team_create_discard_drafts" => self.mcp_drafts(a, false).map(Into::into),
            "team_create_wait" => self.mcp_tc_wait(a),
            #[cfg(not(target_arch = "wasm32"))]
            "file_sync_status" => Ok(ToolResult::json(&self.file_sync_mcp_status(a)).into()),
            #[cfg(not(target_arch = "wasm32"))]
            "file_sync_diff" => self.file_sync_mcp_diff(a).map(|j| ToolResult::json(&j).into()),
            #[cfg(not(target_arch = "wasm32"))]
            "file_sync_attach" => self.mcp_writable().and_then(|_| self.file_sync_mcp_attach(a)).map(|j| ToolResult::json(&j).into()),
            #[cfg(not(target_arch = "wasm32"))]
            "file_sync_apply" => self.mcp_writable().and_then(|_| self.file_sync_mcp_apply(a)).map(|j| ToolResult::json(&j).into()),
            #[cfg(not(target_arch = "wasm32"))]
            "file_sync_detach" => self.file_sync_mcp_detach(a).map(|j| ToolResult::json(&j).into()),
            _ => Err(format!("Unknown tool {tool}")),
        };
        r.unwrap_or_else(|e| Step::Done(ToolResult::error(e)))
    }

    /// Edit-DataModel writes need edit mode.
    fn mcp_writable(&self) -> R<()> {
        if self.game.play.is_some() {
            return Err("Play is running: an edit now would land in the Play DataModel and be lost at Stop. Call stop first, or use run_luau with target \"server\" / \"client\" to change the running game.".into());
        }
        if self.place_loading() {
            return Err("A place is still loading; try again when it has opened.".into());
        }
        Ok(())
    }

    fn mcp_resolve(&self, p: &str) -> R<Ref> {
        tree::resolve(&self.game.doc, p)
    }

    fn mcp_datamodel(&self) -> String {
        match self.game.play.as_ref() {
            None => "edit".into(),
            Some(p) => format!("{} ({:?} shown)", self.mcp_mode(), p.showing).to_lowercase(),
        }
    }

    // ---------------------------------------------------------------- read

    fn mcp_session_info(&self) -> ToolResult {
        let doc = &self.game.doc;
        #[cfg(not(target_arch = "wasm32"))]
        let me = std::process::id() as u64;
        #[cfg(target_arch = "wasm32")]
        let me = 0u64;
        #[cfg(not(target_arch = "wasm32"))]
        let others: Vec<J> = sessions::list().into_iter().filter(|v| v.get("pid").and_then(|p| p.as_u64()) != Some(me)).collect();
        #[cfg(target_arch = "wasm32")]
        let others: Vec<J> = Vec::new();
        let groups: Vec<&str> = super::settings::Group::ALL.iter().filter(|g| self.mcp.settings.groups.allows(**g)).map(|g| g.key()).collect();
        let live = self.mcp_live_activity().map(|l| if l.joined { "connected" } else { "joining" });
        #[cfg(not(target_arch = "wasm32"))]
        let project = self.project.as_ref().map(|p| p.file.display().to_string());
        #[cfg(target_arch = "wasm32")]
        let project: Option<String> = None;
        ToolResult::json(&json!({
            "pid": me,
            "platform": if cfg!(target_arch = "wasm32") { "web" } else { "desktop" },
            "title": doc.title,
            "file": doc.path.as_ref().map(|p| p.display().to_string()),
            "roblox_place": doc.cloud.as_ref().map(|o| {
                #[cfg(not(target_arch = "wasm32"))]
                {
                    json!({ "place_id": o.place_id, "universe_id": o.universe_id, "name": o.name, "experience": o.experience, "version": o.version, "local_copy": o.local_copy })
                }
                #[cfg(target_arch = "wasm32")]
                {
                    json!({ "place_id": o.place_id, "universe_id": o.universe_id, "name": o.name, "experience": o.experience, "version": o.version })
                }
            }),
            "team_create": live,
            "project": project,
            "mode": self.mcp_mode(),
            "datamodel": self.mcp_datamodel(),
            "loading": self.place_loading(),
            "unsaved_changes": doc.dirty(),
            "can_undo": doc.can_undo(),
            "instances": doc.dom.descendants().count(),
            "game_name": doc.dom.get_by_ref(doc.dom.root_ref()).map(|i| i.name.clone()),
            "mcp": { "url": self.mcp.url(), "groups": groups, "confirm": format!("{:?}", self.mcp.settings.confirm).to_lowercase() },
            "other_windows": others,
        }))
    }

    fn mcp_get_tree(&self, a: &J) -> R<ToolResult> {
        let root = self.mcp_resolve(s(a, "path").unwrap_or("game"))?;
        let q = tree::TreeQuery {
            depth: num(a, "depth").map_or(0, |d| d.clamp(1.0, 64.0) as usize),
            class: s(a, "class"),
            name: s(a, "name").map(String::from),
            offset: num(a, "offset").map_or(0, |o| o.max(0.0) as usize),
            limit: num(a, "limit").map_or(200, |l| l.clamp(1.0, 2000.0) as usize),
        };
        if let Some(c) = q.class {
            if !class_exists(c) {
                return Err(format!("{c:?} isn't a class name"));
            }
        }
        let mut out = tree::list(&self.game.doc, root, &q);
        out["datamodel"] = json!(self.mcp_datamodel());
        Ok(ToolResult::json(&out))
    }

    fn mcp_get_properties(&self, a: &J) -> R<ToolResult> {
        let r = self.mcp_resolve(req(a, "path")?)?;
        let doc = &self.game.doc;
        let inst = doc.dom.get_by_ref(r).ok_or("gone")?;
        let class = inst.class.to_string();
        let mut props = serde_json::Map::new();
        let mut attributes = J::Null;
        let mut tags = J::Null;
        let wanted: Option<Vec<String>> = a.get("properties").and_then(|p| p.as_array()).map(|v| v.iter().filter_map(|x| x.as_str().map(String::from)).collect());
        match &wanted {
            Some(names) => {
                for n in names {
                    let v = self
                        .live_sound_prop(r, n)
                        .or_else(|| doc.prop(r, n))
                        .map(|v| tree::value_json(&class, n, &v))
                        .unwrap_or(J::Null);
                    props.insert(n.clone(), v);
                }
            }
            None => {
                let mut names: Vec<_> = inst.properties.keys().copied().collect();
                names.sort_by(|x, y| x.as_str().cmp(y.as_str()));
                for n in names {
                    let v = &inst.properties[&n];
                    match (n.as_str(), v) {
                        ("Source", Variant::String(src)) => {
                            props.insert("Source".into(), json!(format!("<{} lines, {} bytes: get_source>", src.lines().count(), src.len())));
                        }
                        ("Attributes" | "Tags", _) => {}
                        _ => {
                            let val = self.live_sound_prop(r, n.as_str()).unwrap_or_else(|| v.clone());
                            props.insert(n.to_string(), tree::value_json(&class, n.as_str(), &val));
                        }
                    }
                }
                #[cfg(not(target_arch = "wasm32"))]
                if self.game.play.is_none() {
                    let ea = &self.game.edit_audio;
                    if class == "Sound"
                        && (ea.is_loaded(r) || matches!(doc.prop(r, "Playing"), Some(Variant::Bool(true))))
                    {
                        for k in ["IsLoaded", "TimeLength", "IsPlaying", "IsPaused"] {
                            if let Some(val) = self.live_sound_prop(r, k) {
                                props.insert(k.to_string(), tree::value_json(&class, k, &val));
                            }
                        }
                    } else if class == "AudioPlayer" && (ea.is_loaded(r) || ea.preview_ref() == Some(r)) {
                        for k in ["IsReady", "TimeLength", "IsPlaying", "TimePosition"] {
                            if let Some(val) = self.live_sound_prop(r, k) {
                                props.insert(k.to_string(), tree::value_json(&class, k, &val));
                            }
                        }
                    }
                }
            }
        }
        if let Some(Variant::Attributes(at)) = inst.properties.get(&ustr("Attributes")) {
            let mut m = serde_json::Map::new();
            for (k, v) in at.iter() {
                m.insert(k.clone(), tree::attribute_json(v));
            }
            attributes = J::Object(m);
        }
        if let Some(Variant::Tags(t)) = inst.properties.get(&ustr("Tags")) {
            tags = json!(t.iter().collect::<Vec<_>>());
        }
        Ok(ToolResult::json(&json!({
            "path": tree::path(doc, r),
            "id": tree::id(r),
            "class": class,
            "name": inst.name,
            "children": inst.children().len(),
            "properties": props,
            "attributes": attributes,
            "tags": tags,
        })))
    }

    fn mcp_get_source(&self, a: &J) -> R<ToolResult> {
        let r = self.mcp_resolve(req(a, "path")?)?;
        let doc = &self.game.doc;
        let Some(Variant::String(src)) = doc.prop(r, "Source") else {
            return Err(format!("{} has no Source (a {})", tree::path(doc, r), doc.class_of(r).map(|c| c.to_string()).unwrap_or_default()));
        };
        let lines: Vec<&str> = src.lines().collect();
        let first = num(a, "start_line").map_or(1, |n| n.max(1.0) as usize);
        let last = num(a, "end_line").map_or(lines.len(), |n| (n as usize).min(lines.len()));
        let mut out = format!("-- {} ({} lines)\n", tree::path(doc, r), lines.len());
        for (i, l) in lines.iter().enumerate().take(last).skip(first.saturating_sub(1)) {
            out += &format!("{:5}\t{l}\n", i + 1);
        }
        Ok(ToolResult::text(out))
    }

    fn mcp_grep(&self, a: &J) -> R<ToolResult> {
        let pattern = req(a, "pattern")?;
        let limit = num(a, "limit").map_or(200, |l| l.clamp(1.0, 2000.0) as usize);
        let doc = &self.game.doc;
        let mut hits = Vec::new();
        let mut total = 0;
        for inst in doc.dom.descendants() {
            if !rustudio_core::doc::is_a(inst.class.as_str(), "LuaSourceContainer") {
                continue;
            }
            let Some(Variant::String(src)) = inst.properties.get(&ustr("Source")) else { continue };
            if !src.contains(pattern) {
                continue;
            }
            let p = tree::path(doc, inst.referent());
            for (n, l) in src.lines().enumerate() {
                if l.contains(pattern) {
                    total += 1;
                    if hits.len() < limit {
                        let mut t = l.trim().to_string();
                        if t.len() > 200 {
                            t.truncate(200);
                            t.push('…');
                        }
                        hits.push(format!("{p}:{}: {t}", n + 1));
                    }
                }
            }
        }
        let more = if total > hits.len() { format!("\n… {} more matches (raise limit)", total - hits.len()) } else { String::new() };
        Ok(ToolResult::text(if hits.is_empty() { format!("No script contains {pattern:?}") } else { hits.join("\n") + &more }))
    }

    fn mcp_read_output(&self, a: &J) -> ToolResult {
        let out = &self.mcp.output;
        let limit = num(a, "limit").map_or(200, |l| l.clamp(1.0, 5000.0) as usize);
        let levels: Option<Vec<String>> = a.get("levels").and_then(|l| l.as_array()).map(|v| v.iter().filter_map(|x| x.as_str().map(str::to_lowercase)).collect());
        let contains = s(a, "contains").map(str::to_lowercase);
        let since = a.get("since").and_then(|v| v.as_u64());
        let first = out.lines.front().map_or(out.next, |l| l.seq);
        let pick = |l: &&super::OutLine| {
            levels.as_ref().is_none_or(|lv| lv.iter().any(|x| x == l.kind)) && contains.as_ref().is_none_or(|c| l.text.to_lowercase().contains(c))
        };
        let lines: Vec<&super::OutLine> = match since {
            Some(seq) => out.since(seq).filter(pick).take(limit).collect(),
            None => {
                let all: Vec<&super::OutLine> = out.lines.iter().filter(pick).collect();
                all[all.len().saturating_sub(limit)..].to_vec()
            }
        };
        let next = match (since, lines.last()) {
            (Some(_), Some(l)) if lines.len() == limit => l.seq + 1,
            _ => out.next,
        };
        ToolResult::json(&json!({
            "lines": lines.iter().map(|l| json!({ "seq": l.seq, "at": l.at, "level": l.kind, "text": l.text })).collect::<Vec<_>>(),
            "next": next,
            "dropped": since.is_some_and(|s| s < first),
        }))
    }

    // ---------------------------------------------------------------- Luau

    fn mcp_run_luau(&mut self, a: &J) -> R<Step> {
        let code = req(a, "code")?.to_string();
        let target = s(a, "target").unwrap_or("edit");
        let timeout = Duration::from_secs_f64(num(a, "timeout").unwrap_or(15.0).clamp(0.1, 600.0));
        let id = self.mcp.next_eval_id();
        let out_from = self.mcp.output.next;
        let side = match target {
            "edit" => None,
            "server" => Some(Side::Server),
            "client" => Some(Side::Client),
            t => return Err(format!("target must be edit, server or client (not {t:?})")),
        };
        let done = match side {
            None => {
                #[cfg(target_arch = "wasm32")]
                {
                    return Err("Edit-mode Luau eval isn't available in Rustudio Web yet. Use set_properties / set_source / create_instance in edit mode, or start play and pass target \"server\" or \"client\".".into());
                }
                #[cfg(not(target_arch = "wasm32"))]
                {
                    if self.game.play.is_some() {
                        return Err("Play is running; the edit DataModel is put away until Stop. Use target \"server\" or \"client\", or call stop first.".into());
                    }
                    if self.place_loading() {
                        return Err("A place is still loading; try again when it has opened.".into());
                    }
                    let identity = rustudio_engine::runtime::security::COMMAND;
                    self.edit_audio_tick();
                    let ea_len = self.game.edit_audio.lengths.clone();
                    let sync_done = self.plugins.with_edit_vm(&mut self.game.doc, |rt| -> R<Option<J>> {
                        if let Ok(mut w) = rustudio_engine::runtime::world(&rt.lua) {
                            for (&r, &len) in &ea_len {
                                w.input.sound_len.insert(r, len);
                            }
                        }
                        rustudio_player::luau_eval::start(&rt.lua, &code, id, identity)?;
                        rt.dispatch();
                        Ok(rustudio_player::luau_eval::poll(&rt.lua, id))
                    })??;
                    self.edit_audio_tick();
                    if sync_done.is_some() {
                        self.game.doc.commit_pending_script_changes("Run Luau (MCP)");
                    }
                    sync_done.map(|v| (v, 0))
                }
            }
            Some(side) => {
                if !self.game.is_playing() {
                    return Err(format!("Play isn't running: start it with play (mode \"play\" for a client, \"run\" for the server alone) to run Luau on the {side:?}."));
                }
                if side == Side::Client && !self.game.play_sides().contains(&Side::Client) {
                    return Err("This Play session has no client (Run mode): use target \"server\".".into());
                }
                self.game.mcp_eval_start(side, &code, id)?;
                None
            }
        };
        Ok(Step::Wait(Op::Eval { side, id, out_from, done }, timeout))
    }

    fn mcp_eval_poll(&mut self, side: Option<Side>, id: u64) -> Option<J> {
        match side {
            None => {
                #[cfg(not(target_arch = "wasm32"))]
                {
                    match self.plugins.with_edit_vm(&mut self.game.doc, |rt| rustudio_player::luau_eval::poll(&rt.lua, id)) {
                        Ok(r) => r,
                        Err(e) => Some(json!({ "ok": false, "error": e })),
                    }
                }
                #[cfg(target_arch = "wasm32")]
                {
                    let _ = id;
                    Some(json!({ "ok": false, "error": "Edit-mode Luau eval is unavailable on web" }))
                }
            }
            Some(side) => self.game.mcp_eval_poll(side, id),
        }
    }

    // ---------------------------------------------------------------- edits

    /// Property JSON → (name, value) for `class`, all checked before use.
    fn mcp_resolve_props(class: &str, props: &serde_json::Map<String, J>) -> R<Props> {
        let mut out = Vec::new();
        let mut rename = None;
        let mut errors = Vec::new();
        for (k, v) in props {
            match k.as_str() {
                "Name" => match v.as_str() {
                    Some(n) => rename = Some(n.to_string()),
                    None => errors.push("Name: a string".to_string()),
                },
                "Parent" => errors.push("Parent: use move_instance".into()),
                "ClassName" => errors.push("ClassName can't change".into()),
                _ => match rustudio_core::project_values::resolve(class, k, v) {
                    Ok(x) => out.push(x),
                    Err(e) => errors.push(format!("{k}: {e}")),
                },
            }
        }
        if errors.is_empty() {
            Ok((out, rename))
        } else {
            Err(format!("Nothing was changed. {}", errors.join("; ")))
        }
    }

    fn resolve_attributes(
        class: &str,
        mut cur: rbx_dom_weak::types::Attributes,
        attrs: &serde_json::Map<String, J>,
    ) -> R<rbx_dom_weak::types::Attributes> {
        for (k, v) in attrs {
            if v.is_null() {
                cur.remove(k.as_str());
                continue;
            }
            match rustudio_core::project_values::resolve(class, "Attributes", &json!({ "Attributes": { k.clone(): v } })) {
                Ok((_, Variant::Attributes(one))) => {
                    if let Some(x) = one.get(k.as_str()) {
                        cur.insert(k.clone(), x.clone());
                    }
                }
                Ok(_) => return Err(format!("Nothing was changed. Attribute {k}: not an attribute value")),
                Err(e) => return Err(format!("Nothing was changed. Attribute {k}: {e}")),
            }
        }
        Ok(cur)
    }

    fn mcp_set_properties(&mut self, a: &J) -> R<ToolResult> {
        let r = self.mcp_resolve(req(a, "path")?)?;
        let class = self.game.doc.class_of(r).ok_or("gone")?.to_string();
        let empty = serde_json::Map::new();
        let props = a.get("properties").and_then(|p| p.as_object()).unwrap_or(&empty);
        let (mut sets, rename) = Self::mcp_resolve_props(&class, props)?;
        if let Some(attrs) = a.get("attributes").and_then(|p| p.as_object()) {
            let cur = match self.game.doc.prop(r, "Attributes") {
                Some(Variant::Attributes(at)) => at,
                _ => Default::default(),
            };
            let updated = Self::resolve_attributes(&class, cur, attrs)?;
            sets.push(("Attributes".into(), Variant::Attributes(updated)));
        }
        if let Some(tags) = a.get("tags").and_then(|t| t.as_array()) {
            let mut t = rbx_dom_weak::types::Tags::default();
            for x in tags {
                t.push(x.as_str().ok_or("Nothing was changed. tags: strings")?);
            }
            sets.push(("Tags".into(), Variant::Tags(t)));
        } else if a.get("add_tags").is_some() || a.get("remove_tags").is_some() {
            let mut list: Vec<String> = match self.game.doc.prop(r, "Tags") {
                Some(Variant::Tags(existing)) => existing.iter().map(|s| s.to_string()).collect(),
                _ => Vec::new(),
            };
            if let Some(add) = a.get("add_tags").and_then(|t| t.as_array()) {
                for x in add {
                    let s = x.as_str().ok_or("Nothing was changed. add_tags: strings")?;
                    if !list.iter().any(|t| t == s) {
                        list.push(s.to_string());
                    }
                }
            }
            if let Some(rem) = a.get("remove_tags").and_then(|t| t.as_array()) {
                for x in rem {
                    let s = x.as_str().ok_or("Nothing was changed. remove_tags: strings")?;
                    list.retain(|t| t != s);
                }
            }
            let mut t = rbx_dom_weak::types::Tags::default();
            for s in list {
                t.push(&s);
            }
            sets.push(("Tags".into(), Variant::Tags(t)));
        }
        let n = sets.len();
        let source = sets.iter().find(|(k, _)| k == "Source").and_then(|(_, v)| if let Variant::String(s) = v { Some(s.clone()) } else { None });
        if !sets.is_empty() {
            self.game.doc.set_props("Set properties (MCP)", sets.into_iter().map(|(k, v)| (r, ustr(&k), v)).collect(), None);
        }
        if let Some(src) = source {
            self.mcp_sync_buffer(r, src);
        }
        if let Some(name) = &rename {
            self.game.doc.rename(r, name);
        }
        Ok(ToolResult::text(format!("Set {n} value(s){} on {}", if rename.is_some() { " and renamed it" } else { "" }, tree::path(&self.game.doc, r))))
    }

    /// An open script tab shows the new Source.
    fn mcp_sync_buffer(&mut self, r: Ref, src: String) {
        if let Some(buf) = self.scripts.bufs.get_mut(&r) {
            buf.text = src;
        }
    }

    fn mcp_set_source(&mut self, a: &J) -> R<ToolResult> {
        let r = self.mcp_resolve(req(a, "path")?)?;
        let src = req(a, "source")?.to_string();
        let class = self.game.doc.class_of(r).ok_or("gone")?;
        if !rustudio_core::doc::is_a(class.as_str(), "LuaSourceContainer") {
            return Err(format!("{} is a {class}, not a script", tree::path(&self.game.doc, r)));
        }
        let lines = src.lines().count();
        self.game.doc.set_props("Edit script (MCP)", vec![(r, ustr("Source"), Variant::String(src.clone()))], None);
        self.mcp_sync_buffer(r, src);
        let live = if self.live_team_create_ids().is_some() { " (a live draft: team_create_commit_drafts sends it)" } else { "" };
        Ok(ToolResult::text(format!("Wrote {lines} lines to {}{live}", tree::path(&self.game.doc, r))))
    }

    fn mcp_create(&mut self, a: &J) -> R<ToolResult> {
        let parent = self.mcp_resolve(req(a, "parent")?)?;
        let class = req(a, "class")?;
        if !class_exists(class) {
            return Err(format!("{class:?} isn't a class name"));
        }
        let empty = serde_json::Map::new();
        let (props, rename) = Self::mcp_resolve_props(class, a.get("properties").and_then(|p| p.as_object()).unwrap_or(&empty))?;
        let attrs = a
            .get("attributes")
            .and_then(|p| p.as_object())
            .map(|m| Self::resolve_attributes(class, Default::default(), m))
            .transpose()?;
        let tags = a
            .get("tags")
            .and_then(|t| t.as_array())
            .map(|arr| {
                let mut t = rbx_dom_weak::types::Tags::default();
                for x in arr {
                    t.push(x.as_str().ok_or("tags: strings")?);
                }
                Ok::<_, String>(t)
            })
            .transpose()?;
        let name = s(a, "name").map(String::from).or(rename).unwrap_or_else(|| class.to_string());
        let mut b = InstanceBuilder::new(class).with_name(name);
        for (k, v) in props {
            b.add_property(ustr(&k), v);
        }
        if let Some(at) = attrs {
            b.add_property(ustr("Attributes"), Variant::Attributes(at));
        }
        if let Some(t) = tags {
            b.add_property(ustr("Tags"), Variant::Tags(t));
        }
        let r = self.game.doc.insert(parent, b);
        if self.game.doc.dom.get_by_ref(r).map(|i| i.parent()) != Some(parent) {
            return Err("The instance couldn't be made there".into());
        }
        Ok(ToolResult::json(&json!({ "path": tree::path(&self.game.doc, r), "id": tree::id(r) })))
    }

    fn mcp_clone(&mut self, a: &J) -> R<ToolResult> {
        let r = self.mcp_resolve(req(a, "path")?)?;
        let parent = match s(a, "parent") {
            Some(p) => self.mcp_resolve(p)?,
            None => self.game.doc.dom.get_by_ref(r).map(|i| i.parent()).ok_or("gone")?,
        };
        let bytes = self.game.doc.copy(&[r]).ok_or_else(|| format!("{} can't be copied (a service?)", tree::path(&self.game.doc, r)))?;
        let refs = self.game.doc.paste(&bytes, parent, "Clone (MCP)");
        let c = *refs.first().ok_or("The copy couldn't be placed there")?;
        Ok(ToolResult::json(&json!({ "path": tree::path(&self.game.doc, c), "id": tree::id(c) })))
    }

    fn mcp_delete(&mut self, a: &J) -> R<ToolResult> {
        let paths: Vec<&str> = a.get("paths").and_then(|p| p.as_array()).map(|v| v.iter().filter_map(|x| x.as_str()).collect()).unwrap_or_default();
        if paths.is_empty() {
            return Err("paths: a list of instance paths".into());
        }
        let mut refs = Vec::new();
        let mut errors = Vec::new();
        for p in &paths {
            match self.mcp_resolve(p) {
                Ok(r) if self.game.doc.can_edit_structure(r) => refs.push(r),
                Ok(_) => errors.push(format!("{p}: can't be deleted (a service or the DataModel)")),
                Err(e) => errors.push(e),
            }
        }
        if !errors.is_empty() {
            return Err(format!("Nothing was deleted. {}", errors.join("; ")));
        }
        let n = self.game.doc.remove(&refs);
        Ok(ToolResult::text(format!("Deleted {n} instance(s) (with their descendants)")))
    }

    fn mcp_move(&mut self, a: &J) -> R<ToolResult> {
        let r = self.mcp_resolve(req(a, "path")?)?;
        let parent = s(a, "parent").map(|p| self.mcp_resolve(p)).transpose()?;
        let name = s(a, "name");
        if parent.is_none() && name.is_none() {
            return Err("give a parent and/or a name".into());
        }
        if let Some(p) = parent {
            if p == r || self.game.doc.is_ancestor(r, p) {
                return Err("Nothing was moved: the new parent is inside the instance".into());
            }
            if !self.game.doc.can_edit_structure(r) {
                return Err("Nothing was moved: services and the DataModel stay where they are".into());
            }
            if self.game.doc.dom.get_by_ref(r).map(|i| i.parent()) != Some(p) && self.game.doc.reparent(&[r], p) == 0 {
                return Err("Nothing was moved: rustudio refused that parent".into());
            }
        }
        if let Some(n) = name {
            self.game.doc.rename(r, n);
        }
        Ok(ToolResult::json(&json!({ "path": tree::path(&self.game.doc, r), "id": tree::id(r) })))
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn mcp_insert_model(&mut self, a: &J) -> R<ToolResult> {
        let file = path_arg(a, "file")?;
        if let Some(ext) = file.extension().and_then(|e| e.to_str()) {
            let lower = ext.to_ascii_lowercase();
            if matches!(lower.as_str(), "rbxl" | "rbxlx") {
                return Err(format!("{}: is a place file (.{lower}); use open_place instead of insert_model", file.display()));
            }
            if !matches!(lower.as_str(), "rbxm" | "rbxmx") {
                return Err(format!("{}: expected a .rbxm or .rbxmx model file", file.display()));
            }
        }
        let parent = match s(a, "parent") {
            Some(p) => self.mcp_resolve(p)?,
            None => self.game.doc.workspace().ok_or("no Workspace")?,
        };
        let target_pos = match a.get("position") {
            Some(v) => {
                let arr = v.as_array().ok_or("position must be [x, y, z]")?;
                if arr.len() != 3 {
                    return Err("position must have 3 numbers [x, y, z]".into());
                }
                let x = arr[0].as_f64().ok_or("position[0] must be a number")? as f32;
                let y = arr[1].as_f64().ok_or("position[1] must be a number")? as f32;
                let z = arr[2].as_f64().ok_or("position[2] must be a number")? as f32;
                Some([x, y, z])
            }
            None => None,
        };
        let bytes = std::fs::read(&file).map_err(|e| format!("{}: {e}", file.display()))?;
        let refs = self
            .game
            .doc
            .try_paste(&bytes, parent, "Insert model (MCP)")
            .map_err(|e| format!("{}: {e}", file.display()))?;
        if let Some(name) = s(a, "name") {
            if refs.len() == 1 {
                self.game.doc.rename(refs[0], name);
            }
        }
        if let Some(pos) = target_pos {
            self.mcp_move_roots_to(&refs, pos);
        }
        if flag(a, "select", true) && !refs.is_empty() {
            self.select(refs.clone());
        }
        let paths: Vec<_> = refs.iter().map(|r| tree::path(&self.game.doc, *r)).collect();
        let ids: Vec<_> = refs.iter().map(|r| tree::id(*r)).collect();
        Ok(ToolResult::json(&json!({
            "inserted": paths,
            "ids": ids,
            "count": refs.len(),
        })))
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn mcp_move_roots_to(&mut self, roots: &[Ref], target: [f32; 3]) {
        let mut stack = roots.to_vec();
        let mut part_cframes = Vec::new();
        let mut pivot_refs = Vec::new();
        while let Some(r) = stack.pop() {
            let Some(inst) = self.game.doc.dom.get_by_ref(r) else { continue };
            if rustudio_core::doc::is_a(inst.class.as_str(), "BasePart") {
                if let Some(Variant::CFrame(cf)) = self.game.doc.prop(r, "CFrame") {
                    part_cframes.push((r, cf));
                }
            } else if inst.class.as_str() == "Model" {
                if let Some(Variant::CFrame(cf)) = self.game.doc.prop(r, "WorldPivot") {
                    pivot_refs.push((r, cf));
                }
            }
            stack.extend_from_slice(inst.children());
        }
        if part_cframes.is_empty() && pivot_refs.is_empty() {
            return;
        }
        let center = if !part_cframes.is_empty() {
            let n = part_cframes.len() as f32;
            let sum = part_cframes.iter().fold([0.0f32; 3], |acc, (_, cf)| {
                [acc[0] + cf.position.x, acc[1] + cf.position.y, acc[2] + cf.position.z]
            });
            [sum[0] / n, sum[1] / n, sum[2] / n]
        } else {
            let p = pivot_refs[0].1.position;
            [p.x, p.y, p.z]
        };
        let dx = target[0] - center[0];
        let dy = target[1] - center[1];
        let dz = target[2] - center[2];
        let mut changes = Vec::with_capacity(part_cframes.len() + pivot_refs.len());
        for (r, mut cf) in part_cframes {
            cf.position.x += dx;
            cf.position.y += dy;
            cf.position.z += dz;
            changes.push((r, ustr("CFrame"), Variant::CFrame(cf)));
        }
        for (r, mut cf) in pivot_refs {
            cf.position.x += dx;
            cf.position.y += dy;
            cf.position.z += dz;
            changes.push((r, ustr("WorldPivot"), Variant::CFrame(cf)));
        }
        if !changes.is_empty() {
            self.game.doc.set_props("Position model (MCP)", changes, None);
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn mcp_apply_project(&mut self, a: &J) -> R<ToolResult> {
        let dry = flag(a, "dry_run", true);
        if !dry {
            self.mcp_writable()?;
        }
        let file = project_apply::project_file(&path_arg(a, "project")?)?;
        let (snap, warnings) = project_apply::read(&file)?;
        let plan = project_apply::plan(&self.game.doc, &snap, flag(a, "delete_extra", false));
        let mut report = project_apply::report(&self.game.doc, &plan);
        report["project"] = json!(file.display().to_string());
        report["warnings"] = json!(warnings);
        report["dry_run"] = json!(dry);
        if !dry {
            let (made, set, gone) = project_apply::apply(&mut self.game.doc, plan)?;
            for r in self.game.doc.dom.descendants().filter(|i| rustudio_core::doc::is_a(i.class.as_str(), "LuaSourceContainer")).map(|i| i.referent()).collect::<Vec<_>>() {
                if let (Some(buf), Some(Variant::String(src))) = (self.scripts.bufs.get_mut(&r), self.game.doc.prop(r, "Source")) {
                    buf.text = src;
                }
            }
            report["applied"] = json!({ "instances_created": made, "properties_set": set, "instances_deleted": gone });
            if self.live_team_create_ids().is_some() {
                report["next"] = json!("Script Source changes are live drafts: team_create_commit_drafts, then team_create_wait.");
            }
        }
        Ok(ToolResult::json(&report))
    }

    fn mcp_undo(&mut self, undo: bool) -> R<ToolResult> {
        let label = if undo { self.game.doc.can_undo() } else { self.game.doc.can_redo() }.map(String::from);
        let Some(label) = label else {
            return Err(format!("Nothing to {}", if undo { "undo" } else { "redo" }));
        };
        self.run_action(if undo { "undo" } else { "redo" });
        Ok(ToolResult::text(format!("{} {label}", if undo { "Undid" } else { "Redid" })))
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn mcp_plugin(&mut self, tool: &str, a: &J) -> R<ToolResult> {
        if tool == "load_plugin" {
            let file = path_arg(a, "file")?;
            if !file.is_file() {
                return Err(format!("{} isn't a file", file.display()));
            }
            let id = self.plugins.load(crate::plugin_host::PluginSource::File(file.clone()))?;
            return Ok(ToolResult::json(&json!({ "id": id.0, "file": file.display().to_string(), "note": "It starts at the next frame; list_plugins shows its errors, read_output its prints." })));
        }
        let want = a.get("plugin").ok_or("plugin: an id or a name")?;
        let list = self.plugins.loaded();
        let found = list.iter().find(|p| match want {
            J::Number(n) => n.as_u64() == Some(p.id.0 as u64),
            J::String(s) => p.name == *s || s.parse::<u64>().ok() == Some(p.id.0 as u64) || p.source.path().is_some_and(|f| f.display().to_string() == *s),
            _ => false,
        });
        let p = found.ok_or_else(|| format!("No loaded plugin is {want} (loaded: {})", list.iter().map(|p| format!("{} {}", p.id.0, p.name)).collect::<Vec<_>>().join(", ")))?;
        if tool == "reload_plugin" {
            self.plugins.reload(p.id);
            Ok(ToolResult::text(format!("Reloading {} at the next frame", p.name)))
        } else {
            self.plugins.unload(p.id);
            Ok(ToolResult::text(format!("Unloading {} at the next frame", p.name)))
        }
    }

    fn mcp_ui_action(&mut self, a: &J) -> R<ToolResult> {
        let name = req(a, "action")?;
        #[cfg(not(target_arch = "wasm32"))]
        if let Some(t) = crate::plugin_host::Trigger::parse(name) {
            match t {
                crate::plugin_host::Trigger::Button(tb, b) => self.plugin_harness_click(&tb, &b),
                t => self.plugins.trigger(t),
            }
            return Ok(ToolResult::text(format!("Fired {name}")));
        }
        let (enabled, _) = self.action_state(name);
        if !enabled {
            return Err(format!("{name:?} isn't available now (unknown, or greyed out in this state)"));
        }
        self.run_action(name);
        Ok(ToolResult::text(format!("Ran {name}")))
    }

    // ---------------------------------------------------------------- play

    fn mcp_play(&mut self, a: &J) -> R<Step> {
        use crate::studio_ui::RunType;
        if self.game.play.is_some() {
            return Err(format!("Already running ({}); call stop first", self.mcp_mode()));
        }
        let t = match s(a, "mode").unwrap_or("play") {
            "play" => RunType::Test,
            "run" => RunType::Run,
            m => return Err(format!("mode must be play or run (not {m:?})")),
        };
        self.start_run(t);
        Ok(Step::Wait(Op::Play { want: true }, Duration::from_secs(120)))
    }

    fn mcp_stop(&mut self) -> R<Step> {
        if self.game.play.is_none() {
            return Ok(Step::Done(ToolResult::text("Not playing")));
        }
        self.stop_play();
        Ok(Step::Wait(Op::Play { want: false }, Duration::from_secs(60)))
    }

    fn mcp_play_state(&self) -> J {
        json!({
            "mode": self.mcp_mode(),
            "datamodel": self.mcp_datamodel(),
            "sides": self.game.play_sides().iter().map(|s| format!("{s:?}").to_lowercase()).collect::<Vec<_>>(),
        })
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn mcp_send_input(&mut self, a: &J) -> R<Step> {
        use crate::app::HarnessAction as H;
        let steps = a.get("steps").and_then(|s| s.as_array()).ok_or("steps: a list")?;
        let now = self.harness.run.now().ok_or("The input clock isn't running (a --from-play run before Play)")?;
        let mut out = Vec::new();
        let mut until = now;
        for (i, st) in steps.iter().enumerate() {
            let at = now + num(st, "at").unwrap_or(0.0).max(0.0) as f32;
            let bad = |what: &str| format!("Nothing was sent. step {}: {what}", i + 1);
            if let Some(k) = s(st, "key") {
                let (key, mods) = rustudio_player::run_harness::parse_harness_key(k).ok_or_else(|| bad(&format!("{k:?} isn't a key name (egui names: A, Space, Enter, ArrowUp, F1, ctrl+a…)")))?;
                match num(st, "hold") {
                    Some(h) if h > 0.0 => {
                        out.push((at, H::KeyState(key, mods, true)));
                        out.push((at + h as f32, H::KeyState(key, mods, false)));
                        until = until.max(at + h as f32);
                    }
                    _ => out.push((at, H::Key(key, mods))),
                }
            } else if let Some(xy) = st.get("click").and_then(|c| c.as_array()) {
                let v: Vec<f32> = xy.iter().filter_map(|x| x.as_f64().map(|f| f as f32)).collect();
                let [x, y] = v[..] else { return Err(bad("click: [x, y]")) };
                out.push((at, H::Click(x, y)));
            } else if let Some(t) = s(st, "type") {
                out.push((at, H::Text(t.to_string())));
            } else if let Some(n) = num(st, "wheel") {
                out.push((at, H::Wheel(n as f32, None)));
            } else if let Some(m) = st.get("move").and_then(|c| c.as_array()) {
                let v: Vec<f32> = m.iter().filter_map(|x| x.as_f64().map(|f| f as f32)).collect();
                let [dx, dy] = v[..] else { return Err(bad("move: [dx, dy]")) };
                out.push((at, H::MouseMotion(dx, dy)));
            } else {
                return Err(bad("each step needs key, click, type, wheel or move"));
            }
            until = until.max(at);
        }
        self.harness.run.input.actions.extend(out);
        Ok(Step::Wait(Op::Input { until: until + 0.1 }, Duration::from_secs_f32(until - now + 30.0)))
    }

    fn mcp_set_camera(&mut self, a: &J) -> R<ToolResult> {
        let p: Vec<f32> = a.get("position").and_then(|p| p.as_array()).map(|v| v.iter().filter_map(|x| x.as_f64().map(|f| f as f32)).collect()).unwrap_or_default();
        let [x, y, z] = p[..] else { return Err("position: [x, y, z]".into()) };
        let cam = &mut self.game.cam;
        cam.pos = glam::Vec3::new(x, y, z);
        if let Some(yaw) = num(a, "yaw") {
            cam.yaw = (yaw as f32).to_radians();
        }
        if let Some(pitch) = num(a, "pitch") {
            cam.pitch = (pitch as f32).to_radians();
        }
        if let Some(fov) = num(a, "fov") {
            cam.fov_deg = (fov as f32).clamp(1.0, 179.0);
        }
        cam.focus = cam.pos + cam.forward() * 50.0;
        Ok(ToolResult::text("Camera moved"))
    }

    // ---------------------------------------------------------------- places

    fn mcp_may_replace(&self, a: &J) -> R<()> {
        if flag(a, "discard_changes", false) {
            return Ok(());
        }
        if self.game.doc.dirty() && self.live_team_create_ids().is_none() {
            return Err("The open place has unsaved changes. Save them (save_place / ui_action \"save\") or pass discard_changes: true.".into());
        }
        if let Some(l) = self.mcp_live_activity() {
            if l.pending_commits > 0 || !self.mcp_live_drafts().is_empty() || l.unsynced > 0 || l.sync_failed {
                return Err("The live Team Create session has drafts, commits in flight or edits that didn't reach the server (team_create_status). Commit or discard them, or pass discard_changes: true.".into());
            }
        }
        Ok(())
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn mcp_open_place(&mut self, a: &J) -> R<Step> {
        let file = path_arg(a, "file")?;
        if !file.exists() {
            return Err(format!("{} doesn't exist", file.display()));
        }
        self.mcp_may_replace(a)?;
        if self.game.play.is_some() {
            self.stop_play();
        }
        let before = self.game.doc.id;
        self.open_path(file.clone());
        if self.game.doc.id == before {
            return Err(format!("{} didn't open (read_output has the reason)", file.display()));
        }
        Ok(Step::Done(self.mcp_session_info()))
    }

    fn mcp_open_roblox(&mut self, a: &J) -> R<Step> {
        let place = a.get("place_id").and_then(|p| p.as_u64()).ok_or("place_id: a number")?;
        self.mcp_may_replace(a)?;
        if self.game.play.is_some() {
            self.stop_play();
        }
        self.cloud.open_error = None;
        rustudio_account::session::set_place_context(place);
        self.perform_open_cloud(place, a.get("version").and_then(|v| v.as_u64()), flag(a, "local_copy", false));
        Ok(Step::Wait(Op::Load { live: false, frames: 0 }, Duration::from_secs(300)))
    }

    fn mcp_join(&mut self, a: &J) -> R<Step> {
        let universe = a.get("universe_id").and_then(|p| p.as_u64()).ok_or("universe_id: a number")?;
        let place = a.get("place_id").and_then(|p| p.as_u64()).ok_or("place_id: a number")?;
        if self.live_team_create_ids() == Some((universe, place)) {
            return Ok(Step::Done(ToolResult::text("Already in that Team Create session")));
        }
        self.mcp_may_replace(a)?;
        if self.game.play.is_some() {
            self.stop_play();
        }
        self.cloud.open_error = None;
        self.open_team_create(universe, place);
        Ok(Step::Wait(Op::Load { live: true, frames: 0 }, Duration::from_secs(180)))
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn mcp_save_place(&mut self, a: &J) -> R<ToolResult> {
        let file = path_arg(a, "file")?;
        if self.game.play.is_some() {
            return Err("Play is running: stop first (the edit DataModel is put away while Play runs)".into());
        }
        let ext = file.extension().and_then(|e| e.to_str()).unwrap_or("").to_ascii_lowercase();
        let xml = match ext.as_str() {
            "rbxl" | "rbxm" => false,
            "rbxlx" | "rbxmx" => true,
            _ => return Err("file must end in .rbxl or .rbxlx (.rbxm / .rbxmx for a model)".into()),
        };
        if let Some(dir) = file.parent() {
            std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
        }
        if flag(a, "copy", true) {
            let bytes = self.game.doc.encode_all(xml)?;
            std::fs::write(&file, &bytes).map_err(|e| format!("{}: {e}", file.display()))?;
            return Ok(ToolResult::text(format!("Saved a copy ({} bytes, {} instances) to {}; the window's place is unchanged", bytes.len(), self.game.doc.dom.descendants().count(), file.display())));
        }
        if self.live_team_create_ids().is_some() {
            return Err("A live Team Create place can't become a file's place; save a copy (copy: true)".into());
        }
        self.game.doc.save_to(&file)?;
        Ok(ToolResult::text(format!("Saved to {} (now the place's file)", file.display())))
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn mcp_upload_asset(&mut self, a: &J) -> R<Step> {
        let file = path_arg(a, "file")?;
        if !file.is_file() {
            return Err(format!("{} doesn't exist or isn't a file", file.display()));
        }
        let mut item = crate::asset_manager::api::classify_import_file(&file).ok_or_else(|| {
            format!(
                "Unsupported file format for {} (supported: png, jpg, jpeg, bmp, tga, mp3, ogg, wav, flac, rbxm, rbxmx, fbx, obj, gltf, glb)",
                file.display()
            )
        })?;
        if let Some(name) = s(a, "display_name").map(str::trim).filter(|n| !n.is_empty()) {
            item.display_name = name.to_string();
        }
        if let Some(desc) = s(a, "description") {
            item.description = desc.to_string();
        }
        if let Some(at) = s(a, "asset_type") {
            let (asset_type, kind) = parse_asset_type(at)?;
            item.asset_type = asset_type;
            item.kind = kind;
        }
        let group_id = match a.get("group_id") {
            None | Some(J::Null) => None,
            Some(v) => {
                let g = v.as_u64().filter(|&id| id > 0).ok_or("group_id must be a positive integer")?;
                Some(g)
            }
        };
        let asset_id = match a.get("asset_id") {
            None | Some(J::Null) => None,
            Some(v) => {
                let id = v.as_u64().filter(|&id| id > 0).ok_or("asset_id must be a positive integer")?;
                Some(id)
            }
        };
        let expected_price = match a.get("expected_price") {
            None | Some(J::Null) => None,
            Some(v) => Some(v.as_u64().ok_or("expected_price must be a non-negative integer")?),
        };
        let resolve_image_id = flag(a, "resolve_image_id", true);
        let (session, user_id) = if std::env::var_os("RUSTUDIO_NO_SESSION").is_some() {
            None
        } else {
            self.game
                .account
                .shared_client()
                .and_then(|c| c.lock().ok().and_then(|g| g.as_ref().map(|c| (c.session.downloader(), c.user_id()))))
        }
        .ok_or("Not signed in to a Roblox account (sign in via the account button in the top-right corner).")?;
        let meta = UploadMeta {
            display_name: item.display_name.clone(),
            description: item.description.clone(),
            asset_type: item.asset_type,
            kind: item.kind,
            group_id,
            user_id,
            updated: asset_id.is_some(),
        };
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::Builder::new()
            .name("rustudio-mcp-upload".into())
            .spawn(move || {
                let res = crate::asset_manager::api::upload_import_item_ex(
                    &session,
                    &item,
                    group_id,
                    asset_id,
                    expected_price,
                    resolve_image_id,
                );
                let _ = tx.send(res);
            })
            .map_err(|e| format!("Could not start upload thread: {e}"))?;
        Ok(Step::Wait(Op::Upload { rx, meta }, Duration::from_secs(180)))
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn mcp_upload_assets(&mut self, a: &J) -> R<Step> {
        let (jobs, skipped) = collect_batch_upload_items(a)?;
        if jobs.is_empty() {
            return Err(format!(
                "No supported asset files to upload{}",
                if skipped.is_empty() { String::new() } else { format!(" (skipped {} unsupported file(s))", skipped.len()) }
            ));
        }
        let group_id = match a.get("group_id") {
            None | Some(J::Null) => None,
            Some(v) => Some(v.as_u64().filter(|&id| id > 0).ok_or("group_id must be a positive integer")?),
        };
        let expected_price = match a.get("expected_price") {
            None | Some(J::Null) => None,
            Some(v) => Some(v.as_u64().ok_or("expected_price must be a non-negative integer")?),
        };
        let resolve_image_id = flag(a, "resolve_image_id", true);
        let concurrency = num(a, "concurrency").unwrap_or(12.0).clamp(1.0, 32.0) as usize;
        let manifest_path = match a.get("manifest_path") {
            None | Some(J::Null) => None,
            Some(_) => Some(path_arg(a, "manifest_path")?),
        };
        let (session, user_id) = if std::env::var_os("RUSTUDIO_NO_SESSION").is_some() {
            None
        } else {
            self.game
                .account
                .shared_client()
                .and_then(|c| c.lock().ok().and_then(|g| g.as_ref().map(|c| (c.session.downloader(), c.user_id()))))
        }
        .ok_or("Not signed in to a Roblox account (sign in via the account button in the top-right corner).")?;

        let total = jobs.len();
        let timeout_secs = (total as u64 * 15).clamp(180, 1140);
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::Builder::new()
            .name("rustudio-mcp-upload-batch".into())
            .spawn(move || {
                use std::sync::atomic::{AtomicUsize, Ordering};
                use std::sync::{Arc, Mutex};

                let started = Instant::now();
                let slots: Arc<Mutex<Vec<Option<BatchUploadEntry>>>> =
                    Arc::new(Mutex::new((0..total).map(|_| None).collect()));
                let jobs = Arc::new(jobs);

                let run_one = |sess: &rustudio_account::session::Session, idx: usize| -> BatchUploadEntry {
                    let (item, asset_id) = &jobs[idx];
                    let t0 = Instant::now();
                    let result = crate::asset_manager::api::upload_import_item_ex(
                        sess,
                        item,
                        group_id,
                        *asset_id,
                        expected_price,
                        resolve_image_id,
                    );
                    BatchUploadEntry {
                        file: item.path.clone(),
                        display_name: item.display_name.clone(),
                        description: item.description.clone(),
                        asset_type: item.asset_type,
                        kind: item.kind,
                        updated: asset_id.is_some(),
                        ms: t0.elapsed().as_millis(),
                        result,
                    }
                };

                // Warm CSRF on the first item if the session doesn't hold a token yet so the
                // worker pool doesn't all race into duplicate 403 uploads simultaneously.
                let start_idx = if !session.csrf_token_held() && total > 1 {
                    let entry = run_one(&session, 0);
                    slots.lock().unwrap()[0] = Some(entry);
                    1
                } else {
                    0
                };

                let remaining = total.saturating_sub(start_idx);
                let workers = concurrency.min(remaining.max(1));
                let next = Arc::new(AtomicUsize::new(start_idx));
                let mut handles = Vec::with_capacity(workers);
                for w in 0..workers {
                    let sess = session.downloader();
                    let jobs = jobs.clone();
                    let slots = slots.clone();
                    let next = next.clone();
                    let builder = std::thread::Builder::new().name(format!("rustudio-mcp-up-{w}"));
                    if let Ok(h) = builder.spawn(move || loop {
                        let idx = next.fetch_add(1, Ordering::Relaxed);
                        if idx >= jobs.len() {
                            break;
                        }
                        let (item, asset_id) = &jobs[idx];
                        let t0 = Instant::now();
                        let result = crate::asset_manager::api::upload_import_item_ex(
                            &sess,
                            item,
                            group_id,
                            *asset_id,
                            expected_price,
                            resolve_image_id,
                        );
                        let entry = BatchUploadEntry {
                            file: item.path.clone(),
                            display_name: item.display_name.clone(),
                            description: item.description.clone(),
                            asset_type: item.asset_type,
                            kind: item.kind,
                            updated: asset_id.is_some(),
                            ms: t0.elapsed().as_millis(),
                            result,
                        };
                        slots.lock().unwrap()[idx] = Some(entry);
                    }) {
                        handles.push(h);
                    }
                }
                for h in handles {
                    let _ = h.join();
                }

                let entries: Vec<BatchUploadEntry> = slots
                    .lock()
                    .unwrap()
                    .iter_mut()
                    .filter_map(Option::take)
                    .collect();
                let _ = tx.send(BatchUploadOutcome {
                    entries,
                    skipped,
                    elapsed_s: started.elapsed().as_secs_f64(),
                    group_id,
                    user_id,
                    manifest_path,
                });
            })
            .map_err(|e| format!("Could not start batch upload thread: {e}"))?;
        Ok(Step::Wait(Op::UploadBatch { rx }, Duration::from_secs(timeout_secs)))
    }

    // ---------------------------------------------------------------- profiling

    fn mcp_capture_profile(&mut self, a: &J) -> R<Step> {
        if self.mcp.pending.iter().any(|p| matches!(p.op, Op::Profile { .. })) {
            return Err("A profile capture is already in progress in this window.".into());
        }
        let seconds = num(a, "seconds").unwrap_or(3.0).clamp(0.2, 60.0);
        let exact = flag(a, "exact", false);
        let capture_scripts = flag(a, "scripts", true) || exact;
        let sample_hz = num(a, "sample_hz").map(|h| h.clamp(50.0, 10_000.0) as u32);
        let instr = flag(a, "instr", false);
        let gpu = flag(a, "gpu", true);
        let top = num(a, "top").unwrap_or(25.0).clamp(1.0, 200.0) as usize;
        let spikes = num(a, "spikes").unwrap_or(5.0).clamp(0.0, 50.0) as usize;
        let save_path = match a.get("save_path") {
            None | Some(J::Null) => None,
            Some(_) => Some(path_arg(a, "save_path")?),
        };

        let prev_cfg = rustudio_core::profiler::config();
        let was_paused = rustudio_core::profiler::status().paused;
        let prev_script_live = rustudio_engine::script_profiler::live();
        let prev_script_recording = rustudio_engine::script_profiler::recording();
        let prev_script_exact = rustudio_engine::script_profiler::exact();
        let prev_sample_hz = rustudio_engine::script_profiler::sample_hz();

        let mut cfg = prev_cfg.clone();
        cfg.history_secs = cfg.history_secs.max(seconds as f32 + 2.0);
        cfg.instr_mode = instr;
        cfg.gpu_timing = gpu;
        rustudio_core::profiler::set_context(&format!("{} · {}", self.mcp_mode(), self.game.doc.title));
        rustudio_core::profiler::set_config(cfg);
        rustudio_core::profiler::enable();
        rustudio_core::profiler::resume();
        rustudio_core::profiler::clear();

        if capture_scripts {
            if let Some(hz) = sample_hz {
                rustudio_engine::script_profiler::set_sample_hz(hz);
            }
            if exact {
                rustudio_engine::script_profiler::set_exact(true);
                rustudio_engine::script_profiler::clear_recording();
            } else {
                rustudio_engine::script_profiler::set_exact(false);
                rustudio_engine::script_profiler::start_recording(true);
            }
        }

        let guard = ProfileGuard::new(
            prev_cfg,
            was_paused,
            capture_scripts,
            prev_script_live,
            prev_script_recording,
            prev_script_exact,
            prev_sample_hz,
        );
        Ok(Step::Wait(
            Op::Profile {
                started: Instant::now(),
                duration: Duration::from_secs_f64(seconds),
                top,
                spikes,
                save_path,
                capture_scripts,
                guard,
            },
            Duration::from_secs_f64(seconds + 30.0),
        ))
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn mcp_profile_diff(&self, a: &J) -> R<ToolResult> {
        profile_diff(a)
    }

    // ---------------------------------------------------------------- live

    fn mcp_drafts(&mut self, a: &J, commit: bool) -> R<ToolResult> {
        if self.live_team_create_ids().is_none() {
            return Err("This window isn't in a live Team Create session".into());
        }
        let refs: Vec<Ref> = match a.get("paths").and_then(|p| p.as_array()) {
            Some(v) => v.iter().filter_map(|x| x.as_str()).map(|p| self.mcp_resolve(p)).collect::<R<Vec<_>>>()?,
            None => self.mcp_live_drafts(),
        };
        if refs.is_empty() {
            return Ok(ToolResult::text("No script drafts"));
        }
        let mut results = Vec::new();
        let mut failed = false;
        for r in refs {
            let p = tree::path(&self.game.doc, r);
            if commit {
                match self.mcp_commit_draft(r) {
                    Ok(m) => results.push(json!({ "path": p, "result": m })),
                    Err(e) => {
                        failed = true;
                        results.push(json!({ "path": p, "error": e }));
                    }
                }
            } else {
                self.discard_live_draft(r);
                results.push(json!({ "path": p, "result": "discarded; the server's Source is back" }));
            }
        }
        let mut r = ToolResult::json(&json!({ "scripts": results, "next": if commit { "team_create_wait, then team_create_status" } else { "" } }));
        r.is_error = failed;
        Ok(r)
    }

    fn mcp_tc_wait(&mut self, a: &J) -> R<Step> {
        let Some(l) = self.mcp_live_activity() else {
            return Err("This window isn't in a live Team Create session".into());
        };
        let quiet = num(a, "quiet").unwrap_or(3.0).clamp(0.0, 60.0) as f32;
        let timeout = Duration::from_secs_f64(num(a, "timeout").unwrap_or(30.0).clamp(1.0, 600.0));
        Ok(Step::Wait(Op::TcWait { quiet, out_from: self.mcp.output.next, failed_before: l.sync_failed }, timeout))
    }

    /// Warnings and errors in the Output since `seq` (the live sync reports
    /// edits it couldn't send there).
    fn mcp_tc_problems(&self, seq: u64) -> Vec<String> {
        self.mcp
            .output
            .since(seq)
            .filter(|l| l.kind == "warn" || l.kind == "error")
            .map(|l| l.text.clone())
            .take(100)
            .collect()
    }

    // ---------------------------------------------------------------- polling

    /// One frame of a waiting call: Some(answer) when it's done.
    pub(crate) fn mcp_poll(&mut self, op: &mut Op, ctx: &egui::Context) -> Option<ToolResult> {
        match op {
            Op::Eval { side, id, out_from, done } => {
                if done.is_none() {
                    *done = self.mcp_eval_poll(*side, *id).map(|v| (v, 0));
                    if done.is_some() && side.is_none() {
                        self.game.doc.commit_pending_script_changes("Run Luau (MCP)");
                    }
                }
                // Prints reach the Output a frame or two after the chunk.
                let (v, frames) = done.as_mut()?;
                *frames += 1;
                if *frames < 3 {
                    return None;
                }
                if side.is_none() {
                    self.game.doc.commit_pending_script_changes("Run Luau (MCP)");
                }
                let output = self.mcp.output.text_since(*out_from, 400);
                let ok = v["ok"].as_bool().unwrap_or(false);
                let mut body = json!({ "output": output });
                if ok {
                    body["returned"] = v["values"].clone();
                } else {
                    body["error"] = v["error"].clone();
                }
                let mut r = ToolResult::json(&body);
                r.is_error = !ok;
                Some(r)
            }
            #[cfg(not(target_arch = "wasm32"))]
            Op::Shot { save, requested, settled, asked } => self.mcp_poll_shot(ctx, save.clone(), requested, settled, *asked),
            #[cfg(target_arch = "wasm32")]
            Op::Shot { save, requested, settled, asked, readback } => {
                self.mcp_poll_shot_web(ctx, save.clone(), requested, settled, *asked, readback)
            }
            Op::Play { want } => {
                let playing = self.game.play.is_some();
                if playing == *want && (!*want || !self.place_loading()) {
                    let mut st = self.mcp_play_state();
                    st["output_errors"] = json!(self.mcp.output.lines.iter().rev().take(200).filter(|l| l.kind == "error").map(|l| l.text.clone()).take(10).collect::<Vec<_>>());
                    return Some(ToolResult::json(&st));
                }
                None
            }
            #[cfg(not(target_arch = "wasm32"))]
            Op::Input { until } => (self.harness.run.now().unwrap_or(f32::MAX) >= *until).then(|| ToolResult::text("Input sent")),
            #[cfg(target_arch = "wasm32")]
            Op::Input { .. } => Some(ToolResult::error("send_input is unavailable on web")),
            Op::Load { live, frames } => {
                if let Some(e) = self.cloud.open_error.clone() {
                    return Some(ToolResult::error(format!("The place didn't open: {e}")));
                }
                let ready = if *live { self.live_team_create_ids().is_some() } else { !self.place_loading() };
                if !ready {
                    *frames = 0;
                    return None;
                }
                *frames += 1;
                (*frames > 2).then(|| self.mcp_session_info())
            }
            Op::TcWait { quiet, out_from, failed_before } => {
                let Some(l) = self.mcp_live_activity() else {
                    return Some(ToolResult::error(format!(
                        "The Team Create session ended. {}",
                        self.mcp_tc_problems(*out_from).join("\n")
                    )));
                };
                // The last edit queued (else the document's last change).
                let last = l.last_sent.map_or(self.mcp.doc_rev.2, |t| t.max(self.mcp.doc_rev.2));
                let calm = last.elapsed().as_secs_f32() >= *quiet && l.pending_commits == 0;
                if !calm {
                    return None;
                }
                let problems = self.mcp_tc_problems(*out_from);
                let mut st = self.mcp_live_status();
                let failed = l.sync_failed && !*failed_before;
                let ok = !failed && !problems.iter().any(|p| p.contains("Team Create") || p.contains("synchroniz"));
                st["settled"] = json!(true);
                st["sync_failed_during_wait"] = json!(failed);
                st["warnings_since_call"] = json!(problems);
                let mut r = ToolResult::json(&st);
                r.is_error = !ok;
                Some(r)
            }
            #[cfg(not(target_arch = "wasm32"))]
            Op::Upload { rx, meta } => match rx.try_recv() {
                Ok(Ok(uploaded)) => {
                    let asset_id = uploaded.asset_id;
                    self.asset_manager.record_upload(
                        asset_id,
                        meta.display_name.clone(),
                        meta.description.clone(),
                        meta.kind,
                        meta.group_id,
                    );
                    self.info(format!(
                        "{} \"{}\" (rbxassetid://{asset_id})",
                        if meta.updated { "Updated" } else { "Uploaded" },
                        meta.display_name
                    ));
                    let creator = match meta.group_id {
                        Some(gid) => json!({ "group_id": gid }),
                        None => json!({ "user_id": meta.user_id }),
                    };
                    let mut body = json!({
                        "asset_id": asset_id,
                        "content_id": format!("rbxassetid://{asset_id}"),
                        "asset_type": meta.asset_type,
                        "display_name": meta.display_name,
                        "updated": meta.updated,
                        "creator": creator,
                    });
                    if let Some(rev) = uploaded.revision_id {
                        body["revision_id"] = json!(rev);
                    }
                    if let Some(img_id) = uploaded.image_asset_id {
                        body["image_asset_id"] = json!(img_id);
                        body["image_content_id"] = json!(format!("rbxassetid://{img_id}"));
                    }
                    Some(ToolResult::json(&body))
                }
                Ok(Err(e)) => {
                    self.error(format!("Upload failed for \"{}\": {e}", meta.display_name));
                    Some(ToolResult::error(e))
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => None,
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    Some(ToolResult::error("Asset upload thread stopped unexpectedly"))
                }
            },
            #[cfg(not(target_arch = "wasm32"))]
            Op::UploadBatch { rx } => match rx.try_recv() {
                Ok(outcome) => {
                    let mut assets = Vec::new();
                    let mut errors = Vec::new();
                    for e in outcome.entries {
                        match e.result {
                            Ok(uploaded) => {
                                self.asset_manager.record_upload(
                                    uploaded.asset_id,
                                    e.display_name.clone(),
                                    e.description.clone(),
                                    e.kind,
                                    outcome.group_id,
                                );
                                let mut row = json!({
                                    "file": e.file.display().to_string(),
                                    "display_name": e.display_name,
                                    "asset_type": e.asset_type,
                                    "asset_id": uploaded.asset_id,
                                    "content_id": format!("rbxassetid://{}", uploaded.asset_id),
                                    "updated": e.updated,
                                    "ms": e.ms,
                                });
                                if let Some(rev) = uploaded.revision_id {
                                    row["revision_id"] = json!(rev);
                                }
                                if let Some(img_id) = uploaded.image_asset_id {
                                    row["image_asset_id"] = json!(img_id);
                                    row["image_content_id"] = json!(format!("rbxassetid://{img_id}"));
                                }
                                assets.push(row);
                            }
                            Err(err) => {
                                errors.push(json!({
                                    "file": e.file.display().to_string(),
                                    "display_name": e.display_name,
                                    "error": err,
                                    "ms": e.ms,
                                }));
                            }
                        }
                    }
                    let succeeded = assets.len();
                    let failed = errors.len();
                    let total = succeeded + failed;
                    if failed == 0 {
                        self.info(format!("Uploaded {succeeded}/{total} assets in {:.2}s", outcome.elapsed_s));
                    } else {
                        self.warn(format!("Uploaded {succeeded}/{total} assets ({failed} failed) in {:.2}s", outcome.elapsed_s));
                    }
                    let creator = match outcome.group_id {
                        Some(gid) => json!({ "group_id": gid }),
                        None => json!({ "user_id": outcome.user_id }),
                    };
                    let mut body = json!({
                        "total": total,
                        "succeeded": succeeded,
                        "failed": failed,
                        "skipped": outcome.skipped,
                        "elapsed_s": (outcome.elapsed_s * 100.0).round() / 100.0,
                        "creator": creator,
                        "assets": assets,
                        "errors": errors,
                    });
                    if let Some(p) = outcome.manifest_path.as_deref() {
                        if let Some(dir) = p.parent() {
                            if let Err(e) = std::fs::create_dir_all(dir) {
                                return Some(ToolResult::error(format!("{}: {e}", dir.display())));
                            }
                        }
                        match serde_json::to_string_pretty(&body)
                            .map_err(|e| e.to_string())
                            .and_then(|txt| std::fs::write(p, txt).map_err(|e| e.to_string()))
                        {
                            Ok(()) => body["manifest_path"] = json!(p.display().to_string()),
                            Err(e) => body["manifest_error"] = json!(e),
                        }
                    }
                    let mut r = ToolResult::json(&body);
                    r.is_error = succeeded == 0 && failed > 0;
                    Some(r)
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => None,
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    Some(ToolResult::error("Batch asset upload thread stopped unexpectedly"))
                }
            },
            Op::Profile { started, duration, top, spikes, save_path, capture_scripts, guard } => {
                ctx.request_repaint();
                if started.elapsed() < *duration {
                    return None;
                }
                rustudio_core::profiler::pause();
                let mut cap = rustudio_core::profiler::snapshot();
                if *capture_scripts && !cap.extensions.contains_key("scripts") {
                    let snap = rustudio_engine::script_profiler::snapshot();
                    if !snap.scripts.is_empty() || snap.samples > 0 {
                        cap.extensions.insert("scripts".into(), snap.to_json());
                    }
                }
                guard.restore();
                #[cfg(not(target_arch = "wasm32"))]
                if let Some(p) = save_path.as_deref() {
                    if let Some(dir) = p.parent() {
                        if let Err(e) = std::fs::create_dir_all(dir) {
                            return Some(ToolResult::error(format!("{}: {e}", dir.display())));
                        }
                    }
                    if let Err(e) = rustudio_core::profiler::export::save(&cap, p) {
                        return Some(ToolResult::error(format!("{}: {e}", p.display())));
                    }
                }
                let mut report = rustudio_core::profiler::report::report_json(&cap, *top, *spikes);
                #[cfg(not(target_arch = "wasm32"))]
                if let Some(p) = save_path.as_deref() {
                    report["saved_to"] = json!(p.display().to_string());
                }
                #[cfg(target_arch = "wasm32")]
                let _ = save_path;
                Some(ToolResult::json(&report))
            }
        }
    }

    pub(crate) fn mcp_timeout(&mut self, op: &Op) -> ToolResult {
        match op {
            Op::Eval { side, id, out_from, .. } => {
                match side {
                    None => {
                        #[cfg(not(target_arch = "wasm32"))]
                        {
                            let _ = self.plugins.with_edit_vm(&mut self.game.doc, |rt| rustudio_player::luau_eval::forget(&rt.lua, *id));
                            self.game.doc.commit_pending_script_changes("Run Luau (MCP)");
                        }
                    }
                    Some(side) if self.game.is_playing() => self.game.mcp_eval_forget(*side, *id),
                    Some(_) => {}
                }
                let output = self.mcp.output.text_since(*out_from, 200);
                let mut r = ToolResult::json(&json!({ "error": "still running at the timeout; it keeps running in rustudio, its return values are dropped", "output": output }));
                r.is_error = true;
                r
            }
            Op::Shot { .. } => ToolResult::error("The screenshot didn't come back"),
            Op::Play { want: true } => ToolResult::error(format!("Play didn't start in 2 minutes ({}); read_output may say why", self.mcp_mode())),
            Op::Play { want: false } => ToolResult::error("Play didn't stop in a minute"),
            Op::Input { .. } => ToolResult::error("The input wasn't all sent in time"),
            Op::Load { live, .. } => ToolResult::error(if *live { "Still joining the Team Create session (it keeps going; session_info shows when it's in)" } else { "The place is still loading (it keeps going; session_info shows when it's in)" }),
            Op::TcWait { out_from, .. } => {
                let mut st = self.mcp_live_status();
                st["settled"] = json!(false);
                st["warnings_since_call"] = json!(self.mcp_tc_problems(*out_from));
                let mut r = ToolResult::json(&st);
                r.is_error = true;
                r
            }
            #[cfg(not(target_arch = "wasm32"))]
            Op::Upload { .. } => ToolResult::error("Asset upload timed out after 3 minutes"),
            #[cfg(not(target_arch = "wasm32"))]
            Op::UploadBatch { .. } => ToolResult::error("Batch asset upload timed out"),
            Op::Profile { .. } => ToolResult::error("Profile capture timed out"),
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn mcp_poll_shot(&mut self, ctx: &egui::Context, save: Option<PathBuf>, requested: &mut bool, settled: &mut bool, asked: Instant) -> Option<ToolResult> {
        if !*requested {
            let ready = self.game.viewport_rect.is_positive()
                && !self.place_loading()
                && self.game.draw_cache.waiting.is_empty()
                && rustudio_core::assets::content_queue_size() == 0
                && !self.game.assets.busy()
                && !self.game.textures.decoding();
            if !ready && asked.elapsed() < Duration::from_secs(20) {
                ctx.request_repaint();
                return None;
            }
            *requested = true;
            *settled = ready;
            let direct = self.game.renderer.as_ref().zip(self.game.render_state.as_ref()).and_then(|(r, rs)| r.read_frame(rs));
            if let Some((w, h, rgba)) = direct {
                return Some(shot_result(w, h, rgba, save.as_deref(), *settled));
            }
            ctx.send_viewport_cmd(egui::ViewportCommand::Screenshot(Default::default()));
            return None;
        }
        let image = ctx.input(|i| {
            i.raw.events.iter().find_map(|e| match e {
                egui::Event::Screenshot { image, .. } => Some(image.clone()),
                _ => None,
            })
        });
        let image = image?;
        let ppp = ctx.pixels_per_point();
        let (x0, y0, w, h) = crate::app::view_pixels(self.game.viewport_rect, ppp, image.size);
        let mut rgba = Vec::with_capacity(w * h * 4);
        for y in 0..h {
            for x in 0..w {
                let p = image.pixels[(y0 + y) * image.size[0] + x0 + x];
                rgba.extend_from_slice(&[p.r(), p.g(), p.b(), 255]);
            }
        }
        Some(shot_result(w as u32, h as u32, rgba, save.as_deref(), *settled))
    }

    #[cfg(target_arch = "wasm32")]
    fn mcp_poll_shot_web(
        &mut self,
        ctx: &egui::Context,
        _save: Option<PathBuf>,
        requested: &mut bool,
        settled: &mut bool,
        asked: Instant,
        readback: &mut Option<std::sync::mpsc::Receiver<Result<(u32, u32, Vec<u8>), String>>>,
    ) -> Option<ToolResult> {
        if !*requested {
            let ready = self.game.viewport_rect.is_positive()
                && !self.place_loading()
                && self.game.draw_cache.waiting.is_empty()
                && rustudio_core::assets::content_queue_size() == 0
                && !self.game.assets.busy()
                && !self.game.textures.decoding();
            if !ready && asked.elapsed() < Duration::from_secs(12) {
                ctx.request_repaint();
                return None;
            }
            *requested = true;
            *settled = ready;
            let rx = self
                .game
                .renderer
                .as_ref()
                .zip(self.game.render_state.as_ref())
                .and_then(|(r, rs)| r.read_frame_async(rs));
            match rx {
                Some(rx) => {
                    *readback = Some(rx);
                    ctx.request_repaint();
                    return None;
                }
                None => {
                    return Some(ToolResult::error(
                        "No rendered 3D viewport frame yet (open a place so the 3D view is visible).",
                    ));
                }
            }
        }
        if let Some(rs) = self.game.render_state.as_ref() {
            let _ = rs.device.poll(egui_wgpu::wgpu::PollType::Poll);
        }
        let rx = readback.as_ref()?;
        match rx.try_recv() {
            Ok(Ok((w, h, rgba))) => {
                *readback = None;
                Some(shot_result(w, h, rgba, None, *settled))
            }
            Ok(Err(e)) => {
                *readback = None;
                Some(ToolResult::error(e))
            }
            Err(std::sync::mpsc::TryRecvError::Empty) => {
                ctx.request_repaint();
                None
            }
            Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                *readback = None;
                Some(ToolResult::error("GPU screenshot readback cancelled"))
            }
        }
    }
}

/// The view as an MCP image (scaled to at most 1600 wide on desktop, 1280 on web), saved too when asked.
fn shot_result(w: u32, h: u32, mut rgba: Vec<u8>, save: Option<&Path>, settled: bool) -> ToolResult {
    for px in rgba.chunks_exact_mut(4) {
        px[3] = 255;
    }
    let Some(img) = image::RgbaImage::from_raw(w, h, rgba) else {
        return ToolResult::error("The view's pixels didn't make an image");
    };
    #[allow(unused_mut)]
    let mut note = format!("{w}x{h}{}", if settled { "" } else { " (taken before everything had loaded)" });
    #[cfg(not(target_arch = "wasm32"))]
    if let Some(p) = save {
        match img.save(p) {
            Ok(()) => note += &format!(", saved to {}", p.display()),
            Err(e) => return ToolResult::error(format!("{}: {e}", p.display())),
        }
    }
    #[cfg(target_arch = "wasm32")]
    let _ = save;
    let max_w: u32 = if cfg!(target_arch = "wasm32") { 1280 } else { 1600 };
    let img = if w > max_w {
        image::imageops::resize(&img, max_w, (h as f32 * max_w as f32 / w as f32) as u32, image::imageops::FilterType::Triangle)
    } else {
        img
    };
    let mut png = std::io::Cursor::new(Vec::new());
    if let Err(e) = img.write_to(&mut png, image::ImageFormat::Png) {
        return ToolResult::error(format!("PNG: {e}"));
    }
    ToolResult {
        content: vec![json!({ "type": "image", "data": base64(png.get_ref()), "mimeType": "image/png" }), json!({ "type": "text", "text": note })],
        is_error: false,
    }
}

#[cfg(not(target_arch = "wasm32"))]
fn profile_diff(a: &J) -> R<ToolResult> {
    let before = path_arg(a, "before")?;
    let after = path_arg(a, "after")?;
    let top = num(a, "top").unwrap_or(25.0).clamp(1.0, 200.0) as usize;
    let ca = rustudio_core::profiler::export::open(&before).map_err(|e| format!("{}: {e}", before.display()))?;
    let cb = rustudio_core::profiler::export::open(&after).map_err(|e| format!("{}: {e}", after.display()))?;
    Ok(ToolResult::json(&rustudio_core::profiler::report::diff_json(&ca, &cb, top)))
}

#[cfg(not(target_arch = "wasm32"))]
fn collect_dir_files(dir: &Path, recursive: bool, out: &mut Vec<PathBuf>) -> R<()> {
    let entries = std::fs::read_dir(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    let mut paths: Vec<PathBuf> = entries.flatten().map(|e| e.path()).collect();
    paths.sort();
    for p in paths {
        if p.is_dir() {
            if recursive {
                collect_dir_files(&p, true, out)?;
            }
        } else if p.is_file() {
            out.push(p);
        }
    }
    Ok(())
}

/// Parses `dir` and/or `files` for `upload_assets` into `(upload_jobs, skipped_files)`.
#[cfg(not(target_arch = "wasm32"))]
fn collect_batch_upload_items(a: &J) -> R<(Vec<(crate::asset_manager::ImportItem, Option<u64>)>, Vec<String>)> {
    let has_dir = a.get("dir").is_some_and(|v| !v.is_null());
    let has_files = a.get("files").is_some_and(|v| !v.is_null());
    if !has_dir && !has_files {
        return Err("Provide \"dir\" and/or \"files\" to upload_assets".into());
    }
    let mut jobs = Vec::new();
    let mut skipped = Vec::new();
    if has_dir {
        let dir = path_arg(a, "dir")?;
        if !dir.is_dir() {
            return Err(format!("{} doesn't exist or isn't a directory", dir.display()));
        }
        let recursive = flag(a, "recursive", false);
        let mut found = Vec::new();
        collect_dir_files(&dir, recursive, &mut found)?;
        for p in found {
            match crate::asset_manager::api::classify_import_file(&p) {
                Some(item) => jobs.push((item, None)),
                None => skipped.push(p.display().to_string()),
            }
        }
    }
    if has_files {
        let arr = a
            .get("files")
            .and_then(|v| v.as_array())
            .ok_or("\"files\" must be an array of file paths or objects")?;
        for entry in arr {
            let (file, display_name, description, asset_type, asset_id) = match entry {
                J::String(p) => {
                    let pb = PathBuf::from(p);
                    if !pb.is_absolute() {
                        return Err(format!("{p:?} must be an absolute path"));
                    }
                    (pb, None, None, None, None)
                }
                J::Object(_) => {
                    let pb = path_arg(entry, "file")?;
                    let dn = s(entry, "display_name").map(str::trim).filter(|n| !n.is_empty()).map(str::to_string);
                    let desc = s(entry, "description").map(str::to_string);
                    let at = s(entry, "asset_type").map(str::to_string);
                    let aid = match entry.get("asset_id") {
                        None | Some(J::Null) => None,
                        Some(v) => Some(v.as_u64().filter(|&id| id > 0).ok_or("asset_id must be a positive integer")?),
                    };
                    (pb, dn, desc, at, aid)
                }
                _ => return Err("Each entry in \"files\" must be a string path or an object with \"file\"".into()),
            };
            if !file.is_file() {
                return Err(format!("{} doesn't exist or isn't a file", file.display()));
            }
            let mut item = crate::asset_manager::api::classify_import_file(&file).ok_or_else(|| {
                format!(
                    "Unsupported file format for {} (supported: png, jpg, jpeg, bmp, tga, mp3, ogg, wav, flac, rbxm, rbxmx, fbx, obj, gltf, glb)",
                    file.display()
                )
            })?;
            if let Some(name) = display_name {
                item.display_name = name;
            }
            if let Some(desc) = description {
                item.description = desc;
            }
            if let Some(at) = asset_type {
                let (t, k) = parse_asset_type(&at)?;
                item.asset_type = t;
                item.kind = k;
            }
            jobs.push((item, asset_id));
        }
    }
    Ok((jobs, skipped))
}

/// Maps an explicit `asset_type` override to the Roblox Assets API type and
/// Asset Manager kind.
#[cfg(not(target_arch = "wasm32"))]
fn parse_asset_type(s: &str) -> R<(&'static str, crate::asset_manager::AssetKind)> {
    use crate::asset_manager::AssetKind;
    match s {
        "Decal" | "Image" => Ok(("Decal", AssetKind::Image)),
        "Audio" => Ok(("Audio", AssetKind::Audio)),
        "Model" => Ok(("Model", AssetKind::Model)),
        "Animation" => Ok(("Animation", AssetKind::Animation)),
        other => Err(format!("Unsupported asset_type {other:?} (expected Decal, Image, Audio, Model, or Animation)")),
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    #[test]
    fn base64_matches_the_standard() {
        assert_eq!(super::base64(b""), "");
        assert_eq!(super::base64(b"f"), "Zg==");
        assert_eq!(super::base64(b"fo"), "Zm8=");
        assert_eq!(super::base64(b"foo"), "Zm9v");
        assert_eq!(super::base64(b"foobar"), "Zm9vYmFy");
    }

    #[test]
    fn parse_asset_type_maps_known_types_and_rejects_unknown() {
        use crate::asset_manager::AssetKind;
        assert_eq!(super::parse_asset_type("Decal").unwrap(), ("Decal", AssetKind::Image));
        assert_eq!(super::parse_asset_type("Image").unwrap(), ("Decal", AssetKind::Image));
        assert_eq!(super::parse_asset_type("Audio").unwrap(), ("Audio", AssetKind::Audio));
        assert_eq!(super::parse_asset_type("Model").unwrap(), ("Model", AssetKind::Model));
        assert_eq!(super::parse_asset_type("Animation").unwrap(), ("Animation", AssetKind::Animation));
        assert!(super::parse_asset_type("Place").is_err());
    }

    #[test]
    fn profile_diff_compares_saved_rsprof_captures() {
        let dir = std::env::temp_dir().join(format!("rustudio-mcp-prof-diff-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let a_path = dir.join("a.rsprof");
        let b_path = dir.join("b.rsprof");
        let cap = rustudio_core::profiler::Capture::new();
        rustudio_core::profiler::export::save(&cap, &a_path).unwrap();
        rustudio_core::profiler::export::save(&cap, &b_path).unwrap();

        let res = super::profile_diff(&json!({
            "before": a_path.display().to_string(),
            "after": b_path.display().to_string(),
            "top": 5
        }))
        .unwrap();
        assert!(!res.is_error);
        let text = res.summary();
        let v: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(v["schema"].as_str(), Some("rustudio-profile-diff/1"));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn profile_guard_restores_profiler_on_drop() {
        let prev_cfg = rustudio_core::profiler::config();
        let was_enabled = rustudio_core::profiler::is_enabled();
        let was_paused = rustudio_core::profiler::status().paused;
        let prev_live = rustudio_engine::script_profiler::live();
        let prev_rec = rustudio_engine::script_profiler::recording();
        let prev_exact = rustudio_engine::script_profiler::exact();
        let prev_hz = rustudio_engine::script_profiler::sample_hz();

        rustudio_core::profiler::enable();
        rustudio_engine::script_profiler::set_sample_hz(500);
        rustudio_engine::script_profiler::start_recording(true);
        {
            let _guard = super::ProfileGuard::new(
                prev_cfg.clone(),
                was_paused,
                true,
                prev_live,
                prev_rec,
                prev_exact,
                prev_hz,
            );
            assert!(rustudio_core::profiler::is_enabled());
            assert!(rustudio_engine::script_profiler::recording());
        }
        assert_eq!(rustudio_core::profiler::is_enabled(), was_enabled);
        assert_eq!(rustudio_engine::script_profiler::recording(), prev_rec);
        assert_eq!(rustudio_engine::script_profiler::live(), prev_live);
        assert_eq!(rustudio_engine::script_profiler::exact(), prev_exact);
        assert_eq!(rustudio_engine::script_profiler::sample_hz(), prev_hz);
    }

    #[test]
    fn collect_batch_upload_items_scans_dir_and_parses_file_objects() {
        let dir = std::env::temp_dir().join(format!("rustudio-mcp-batch-{}", std::process::id()));
        let sub = dir.join("nested");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&sub).unwrap();
        let a_png = dir.join("a.png");
        let b_txt = dir.join("notes.txt");
        let c_glb = sub.join("c.glb");
        std::fs::write(&a_png, b"png").unwrap();
        std::fs::write(&b_txt, b"ignore").unwrap();
        std::fs::write(&c_glb, b"glb").unwrap();

        // Non-recursive scan skips notes.txt and nested/c.glb
        let (jobs, skipped) = super::collect_batch_upload_items(&json!({
            "dir": dir.display().to_string(),
        }))
        .unwrap();
        assert_eq!(jobs.len(), 1);
        assert_eq!(jobs[0].0.display_name, "a");
        assert_eq!(skipped.len(), 1);

        // Recursive scan picks up nested/c.glb too
        let (jobs, skipped) = super::collect_batch_upload_items(&json!({
            "dir": dir.display().to_string(),
            "recursive": true,
        }))
        .unwrap();
        assert_eq!(jobs.len(), 2);
        assert_eq!(skipped.len(), 1);

        // Explicit files array with object overrides
        let (jobs, _) = super::collect_batch_upload_items(&json!({
            "files": [
                a_png.display().to_string(),
                { "file": c_glb.display().to_string(), "display_name": "HeroMesh", "asset_id": 42 }
            ]
        }))
        .unwrap();
        assert_eq!(jobs.len(), 2);
        assert_eq!(jobs[1].0.display_name, "HeroMesh");
        assert_eq!(jobs[1].1, Some(42));

        assert!(super::collect_batch_upload_items(&json!({})).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn path_arg_expands_tilde_and_rejects_relative() {
        assert!(super::path_arg(&json!({ "file": "relative/model.rbxm" }), "file").is_err());
        let p = super::path_arg(&json!({ "file": "~/model.rbxm" }), "file").unwrap();
        assert!(p.is_absolute());
        assert!(p.ends_with("model.rbxm"));
    }

    #[test]
    fn resolve_attributes_sets_and_removes_values() {
        let mut cur = rbx_dom_weak::types::Attributes::new();
        cur.insert("Keep".into(), rbx_dom_weak::types::Variant::Float64(1.0));
        cur.insert("Drop".into(), rbx_dom_weak::types::Variant::Bool(true));
        let patch = json!({
            "Drop": null,
            "Health": 100,
            "Label": "Boss",
        });
        let updated = super::Editor::resolve_attributes("Part", cur, patch.as_object().unwrap()).unwrap();
        assert!(updated.get("Drop").is_none());
        assert_eq!(updated.get("Keep"), Some(&rbx_dom_weak::types::Variant::Float64(1.0)));
        assert_eq!(updated.get("Health"), Some(&rbx_dom_weak::types::Variant::Float64(100.0)));
        assert_eq!(updated.get("Label"), Some(&rbx_dom_weak::types::Variant::String("Boss".into())));
    }
}
