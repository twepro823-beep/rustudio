//! Places stored on Roblox (docs/MECHANICS.md, round 27), the way Studio opens
//! them: File > Open from Roblox (Recent, My Experiences, Group Experiences,
//! Shared with Me, a place ID or link), a version picker, the download
//! cache that reopens a place offline, the document's cloud origin, Save to
//! Roblox / Publish with the version check against the server, and the
//! Team Create status. Network work runs on threads (as account_ui.rs);
//! results come back over a channel and are polled each frame.

use std::collections::{HashMap, HashSet};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::Arc;

use egui::RichText;
use rustudio_account::cloud::{CloudPlace, GroupInfo, RecentPlace, VersionInfo};
use rustudio_account::{
    open_mode, parse_place_ref, CloudApi, CloudOrigin, OpenMode, Endpoints, Experience, ExperienceSource, PlaceCache,
    SaveOutcome, TeamCreateStatus, VersionType,
};

use crate::app::{Editor, Level, PendingAction};
use rustudio_core::doc::{DocKind, Document};
use rustudio_engine::theme;

type Listing = Option<Result<Vec<Experience>, String>>;

/// An experience list that loads a page at a time.
#[derive(Default)]
pub(crate) struct Paged {
    pub list: Listing,
    pub page: u32,
    pub more: bool,
    pub loading: bool,
    /// `list` is the last session's first page (the Start Page's disk
    /// cache), shown until page 0 arrives and replaces it.
    pub refreshing: bool,
}

impl Paged {
    pub fn fresh() -> Paged {
        Paged { list: Some(Ok(Vec::new())), more: true, ..Default::default() }
    }

    /// The page to ask for next, marking it as on its way; None while one
    /// is on its way or when there are no more.
    pub fn next_page(&mut self) -> Option<u32> {
        if self.loading || !self.more {
            return None;
        }
        self.loading = true;
        Some(self.page)
    }

    /// Adds an arrived page. One from before a Refresh has the wrong number
    /// and is dropped.
    pub fn arrived(&mut self, page: u32, r: Result<(Vec<Experience>, bool), String>) {
        if page != self.page {
            return;
        }
        self.loading = false;
        let refreshing = std::mem::take(&mut self.refreshing);
        match r {
            Ok((rows, more)) if refreshing => {
                self.list = Some(Ok(rows));
                self.page = 1;
                self.more = more;
            }
            // The cached page stays when the refresh fails (offline).
            Err(_) if refreshing => self.more = false,
            Ok((rows, more)) => {
                if let Some(Ok(list)) = &mut self.list {
                    list.extend(rows);
                }
                self.page += 1;
                self.more = more;
            }
            Err(e) => {
                self.list = Some(Err(e));
                self.more = false;
            }
        }
    }
}

/// Builds the API for a job (the self-test swaps in a mock server's).
pub type ApiFactory = Arc<dyn Fn() -> Option<CloudApi> + Send + Sync>;

/// Summary of one live collaborator peer in an active Team Create session.
#[derive(Debug, Clone)]
pub(crate) struct LivePeerInfo {
    pub user_id: u64,
    pub name: String,
    pub is_self: bool,
    pub cframe: Option<rbx_types::CFrame>,
    pub idle: bool,
    pub script_guid: String,
    pub script_line: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PickerTab {
    Recent,
    Mine,
    Groups,
    Shared,
}

impl PickerTab {
    const ALL: [PickerTab; 4] = [PickerTab::Recent, PickerTab::Mine, PickerTab::Groups, PickerTab::Shared];

    pub fn parse(s: &str) -> Option<PickerTab> {
        Some(match s.to_ascii_lowercase().as_str() {
            "recent" => PickerTab::Recent,
            "mine" | "my" => PickerTab::Mine,
            "groups" | "group" => PickerTab::Groups,
            "shared" => PickerTab::Shared,
            _ => return None,
        })
    }

    fn label(self) -> &'static str {
        match self {
            PickerTab::Recent => "Recent",
            PickerTab::Mine => "My Experiences",
            PickerTab::Groups => "Group Experiences",
            PickerTab::Shared => "Shared with Me",
        }
    }
}

/// A place downloaded (or read from the cache), ready to become the document.
pub struct Opened {
    pub origin: CloudOrigin,
    pub bytes: Vec<u8>,
    /// Why the cached copy was used instead of Roblox's, if it was.
    pub offline: Option<String>,
    pub cache_file: Option<std::path::PathBuf>,
}

enum Msg {
    Log(Level, String),
    Page(ExperienceSource, u32, Result<(Vec<Experience>, bool), String>),
    Groups(Result<Vec<GroupInfo>, String>),
    Places(u64, Result<Vec<CloudPlace>, String>),
    Icon(u64, egui::ColorImage),
    Versions(u64, Result<Vec<VersionInfo>, String>),
    Opened(Box<Opened>),
    OpenFailed(String),
    /// Team Create is on: Studio would join, not download.
    TeamCreateOn(Box<CloudOrigin>),
    Status(u64, TeamCreateStatus),
    SaveFinished(SaveJob, Result<SaveOutcome, String>),
    Done,
}

/// The newer server version that stopped a save, and what was being done.
#[derive(Debug, Clone, Copy)]
pub struct Conflict {
    pub opened: u64,
    pub server: u64,
    pub vt: VersionType,
}

struct SaveJob {
    document: u64,
    revision: u64,
    universe: u64,
    place: u64,
    vt: VersionType,
    from_dialog: bool,
    is_save_as: bool,
    relink: bool,
    source_place_name: String,
    origin: Option<CloudOrigin>,
}

/// Formats Studio's exact purple `MESSAGE_SYSTEM` Output line on a successful
/// Save to Roblox / Publish to Roblox.
fn format_cloud_save_message(
    vt: VersionType,
    place_name: &str,
    game_name: &str,
    is_save_as: bool,
    still_editing: Option<&str>,
) -> String {
    let publish = vt == VersionType::Published;
    if !is_save_as {
        return if publish {
            format!("Published new changes in \"{place_name}\" to Roblox.")
        } else {
            format!("Saved new changes in \"{place_name}\" to Roblox.")
        };
    }
    let same_name = game_name.is_empty() || place_name == game_name;
    match (publish, still_editing, same_name) {
        (true, Some(editing), true) => format!("Published \"{place_name}\" to Roblox, but you are still editing \"{editing}\"."),
        (true, Some(editing), false) => format!("Published \"{place_name}\" to \"{game_name}\" in Roblox, but you are still editing \"{editing}\"."),
        (false, Some(editing), true) => format!("Saved \"{place_name}\" to Roblox, but you are still editing \"{editing}\"."),
        (false, Some(editing), false) => format!("Saved \"{place_name}\" to \"{game_name}\" in Roblox, but you are still editing \"{editing}\"."),
        (true, None, true) => format!("Published \"{place_name}\" to Roblox."),
        (true, None, false) => format!("Published \"{place_name}\" to \"{game_name}\" in Roblox."),
        (false, None, true) => format!("Saved \"{place_name}\" to Roblox."),
        (false, None, false) => format!("Saved \"{place_name}\" to \"{game_name}\" in Roblox."),
    }
}

/// Formats Studio's exact purple `MESSAGE_SYSTEM` Output line when a cloud
/// publish or save fails.
fn format_cloud_save_failed(vt: VersionType, place_name: &str) -> String {
    if vt == VersionType::Published {
        format!("{place_name} publish failed.")
    } else {
        format!("{place_name} save failed.")
    }
}

const MAX_LIVE_SAVE_ATTEMPTS: u8 = 3;
const MAX_LIVE_RECONNECT_ATTEMPTS: u32 = 5;

struct LiveSave {
    revision: u64,
    vt: VersionType,
    from_dialog: bool,
    sent: Option<std::time::Instant>,
    attempts: u8,
}

struct LiveReconnect {
    universe: u64,
    place: u64,
    doc_id: u64,
    attempt: u32,
    next_at: std::time::Instant,
    ask_dirty_choice: bool,
}

fn reconnect_backoff_secs(attempt: u32) -> u64 {
    1u64 << attempt.min(4) // 1, 2, 4, 8, 16 s
}

/// One Team Create edit that did not reach the server.
pub(crate) struct UnsyncedEdit {
    pub(crate) reference: Option<rbx_types::Ref>,
    pub(crate) path: Option<String>,
    pub(crate) message: String,
}

struct LiveView {
    session: rustudio_net::live::LiveSession,
    model: rustudio_net::model::LiveModel,
    origin: Option<CloudOrigin>,
    place: u64,
    universe: u64,
    document_id: Option<u64>,
    requested_document_id: u64,
    owner_user: Option<u64>,
    own_player: Option<u64>,
    publish_service: Option<u64>,
    save_pending: Option<LiveSave>,
    sync_failed: bool,
    /// The last poll ran out of time with events still queued (the server's
    /// backlog after a long Play): the next poll gets a bigger budget so the
    /// catch-up ends quickly instead of replaying collaborators' cameras.
    backlogged: bool,
    drafts: crate::live_drafts::DraftStore,
    script_service: Option<u64>,
    version_control_service: Option<u64>,
    remote_cursor_service: Option<u64>,
    collaborators_service: Option<u64>,
    script_configuration_sent: bool,
    next_script_request: i64,
    /// Pending `SendAtomicOperation` requests: `(server_id, sent_at, text, is_live_auto)`.
    script_commits: HashMap<i64, (u64, std::time::Instant, String, bool)>,
    /// Active Jupiter OT live-scripting sessions keyed by local script `Ref`.
    live_ot_sessions: HashMap<rbx_types::Ref, rustudio_net::jupiter::JupiterClient>,
    /// Reverse lookup from `LiveScriptingService` session id to local script `Ref`.
    ot_by_session_id: HashMap<i32, rbx_types::Ref>,
    next_ot_session_id: i32,
    /// Peer remote cursors per open script (`RemoteCursorService`).
    remote_cursors: HashMap<rbx_types::Ref, Vec<rustudio_net::jupiter::UserCursors>>,
    /// Peer script editors reported by `VersionControlService` (`script_guid -> user_ids`).
    vc_script_editors: HashMap<String, HashSet<u64>>,
    /// Script GUIDs for which we sent `VersionControlService.ScriptStartEdit`.
    vc_editing_scripts: HashSet<String>,
    /// Last `CollaboratorsService` status enum we requested (`1=Editing3D, 2=Scripting, 3=PrivateScripting`).
    last_collab_status: Option<u32>,
    /// Throttle for outbound `RemoteCursorService` updates per script.
    last_remote_cursor_sent: HashMap<rbx_types::Ref, ((usize, usize, usize, usize), std::time::Instant)>,
    /// Metadata for drafts whose script was deleted on the server (`server_id -> (name, class, guid)`).
    deleted_drafts: HashMap<u64, (String, String, String)>,
    last_presence: std::time::Instant,
    last_camera: Option<[f32; 5]>,
    /// What each referent sent this session is (by path), for reports.
    labels: HashMap<u64,String>,
    /// Referents this session deleted: `(local ref, path, log label)`. A later
    /// server op naming one means the server did not apply the delete.
    deleted: HashMap<u64, (rbx_types::Ref, String, String)>,
    /// Document edits queued, newest last: (when, what), for the report a
    /// disconnect gives of edits the server may not have applied.
    sent: std::collections::VecDeque<(std::time::Instant,String)>,
    /// Edits that were not sent at all this session.
    unsynced: Vec<UnsyncedEdit>,
    collaborators: HashSet<rbx_types::Ref>,
    players: HashMap<u64,u64>,
    selections: HashMap<u64,Vec<u64>>,
    last_selection: Option<Vec<rbx_types::Ref>>,
    last_activity: std::time::Instant,
    last_active: Option<bool>,
    /// The place's saved terrain voxels (SmoothGrid), fetched when the join
    /// brought a Terrain without any (`saved_terrain`).
    saved_terrain: Option<std::sync::mpsc::Receiver<SavedPlaceTerrain>>,
    terrain_lods: HashMap<[i32; 3], u8>,
}

pub struct CloudUi {
    /// File > Open from Roblox.
    pub open: bool,
    pub live_collaborators_open: bool,
    /// Projected 2D name labels for active Team Create collaborators (drawn in `viewport.rs`).
    pub collaborator_labels: Vec<(glam::Vec3, String)>,
    /// File > Experience Settings (the place's info).
    pub settings_open: bool,
    pub tab: PickerTab,
    pub cache: PlaceCache,
    pub endpoints: Endpoints,
    /// Set by the self-test: jobs use this API instead of the session's.
    pub api_override: Option<ApiFactory>,
    tx: Sender<Msg>,
    rx: Receiver<Msg>,
    jobs: usize,
    lists: HashMap<ExperienceSource, Paged>,
    groups: Option<Result<Vec<GroupInfo>, String>>,
    group_sel: Option<u64>,
    places: HashMap<u64, Result<Vec<CloudPlace>, String>>,
    icons: HashMap<u64, egui::TextureHandle>,
    icon_images: Vec<(u64, egui::ColorImage)>,
    icons_asked: HashSet<u64>,
    expanded: HashSet<u64>,
    /// The place whose versions are shown: (place id, name).
    versions_of: Option<(u64, String)>,
    versions: HashMap<u64, Result<Vec<VersionInfo>, String>>,
    version_input: String,
    pub url_input: String,
    pub url_error: Option<String>,
    opened: Option<Opened>,
    /// The last open that failed (shown in the picker; the self-test reads it).
    pub open_error: Option<String>,
    live: Option<LiveView>,
    /// The opening / joining dialog (src/join_ui.rs).
    pub join: Option<crate::join_ui::JoinProgress>,
    /// Opens cancelled from the dialog whose worker hasn't answered yet.
    open_cancelled: u32,
    live_origin: Option<CloudOrigin>,
    /// Team Create and edit access of the open document's universe.
    pub status: Option<(u64, TeamCreateStatus)>,
    pub conflict: Option<Conflict>,
    conflict_from_dialog: bool,
    save_pending: bool,
    upload_mode: Option<(u64, VersionType)>,
    upload_result: Option<Result<Option<u64>, String>>,
    pub save_error: Option<String>,
    /// The last save that went through: (version, Saved/Published).
    pub last_saved: Option<(u64, VersionType)>,
    window_title: String,
    /// `--open-roblox` / `--roblox-picker`: done once the session is checked.
    pub open_when_ready: Option<(u64, Option<u64>, bool)>,
    /// Save to Roblox / Publish asked for a local copy: confirm first.
    pub confirm_copy_save: Option<VersionType>,
    pub picker_when_ready: Option<PickerTab>,
    /// Opens of a Roblox place still downloading (Opened / OpenFailed /
    /// TeamCreateOn ends one).
    opening: u32,
    /// Play pressed while the opened place was still loading: it starts once
    /// the place (and so its PlaceId / GameId) is in, as Studio only lets Play
    /// run on a loaded DataModel.
    play_when_loaded: Option<rustudio_engine::runtime::RunMode>,
    /// The live session that ended while its document stays open.
    ended_live: Option<live_status::EndedLive>,
    live_reconnect: Option<LiveReconnect>,
    /// Team Create account-risk confirmation pending before joining a live session.
    tc_confirm: Option<CloudOrigin>,
    /// User acknowledged the unofficial Team Create protocol warning this session
    /// (or permanently via "Don't show this again").
    tc_risk_accepted: bool,
    /// Checkbox state inside the Team Create warning modal.
    tc_dont_show_again: bool,
}

// The MCP server's view of the live session (src/mcp).
#[path = "cloud_mcp.rs"]
mod mcp_hooks;
// The status bar's connection indicator and what leaving the live document loses.
#[path = "live_status.rs"]
pub(crate) mod live_status;
pub(crate) use mcp_hooks::DraftState;

fn live_source_text(value:&rustudio_net::replicator::PropValue)->Option<String> {
    use rustudio_net::replicator::PropValue as P;
    match value {P::String(text)=>Some(text.clone()),P::SharedString(bytes)|P::CachedSharedString{bytes,..}=>String::from_utf8(bytes.clone()).ok(),_=>None}
}

/// How long after an edit is sent a disconnect still leaves it in doubt.
const UNCONFIRMED_WINDOW: std::time::Duration = std::time::Duration::from_secs(10);

fn tc_warning_marker_path() -> std::path::PathBuf {
    dirs::config_dir()
        .unwrap_or_else(|| std::path::PathBuf::from("."))
        .join("rustudio")
        .join("tc-warning-accepted")
}

fn tc_warning_persisted() -> bool {
    tc_warning_marker_path().is_file()
}

fn persist_tc_warning_accepted() {
    let path = tc_warning_marker_path();
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let _ = std::fs::write(&path, "accepted\n");
}

/// The server's reason, when the stream reset carries a Roblox disconnect
/// code (QUIC application error `0x100_0000_0000 | code`; the texts are
/// Studio's own, checks/tc/disconnect_codes.txt).
fn disconnect_reason(error: &str) -> String {
    let code = error.rsplit("error ").next().and_then(|n| n.trim().parse::<u64>().ok()).filter(|c| c >> 40 == 1).map(|c| c & 0xffff);
    let text = match code {
        Some(0x102) => "unsupported version",
        Some(0x103) => "protocol mismatch",
        Some(0x104) => "the server could not read an edit rustudio sent (Error while receiving data)",
        Some(0x105) => "Error while streaming data",
        Some(0x106) => "Error while sending data",
        Some(0x109) => "Error processing ticket",
        Some(0x114) => "the same account joined from somewhere else",
        _ => return error.to_string(),
    };
    format!("{text} ({error})")
}

#[cfg(test)]
#[test]
fn disconnect_codes_name_the_server_reason() {
    let reason = disconnect_reason("The replication stream ended: stream reset by peer: error 1099511628036");
    assert!(reason.starts_with("the server could not read an edit"), "{reason}");
    assert_eq!(disconnect_reason("The Team Create connection ended"), "The Team Create connection ended");
}

impl CloudUi {
    pub fn new() -> Self {
        let (tx, rx) = channel();
        CloudUi {
            open: false,
            live_collaborators_open: false,
            collaborator_labels: Vec::new(),
            settings_open: false,
            tab: PickerTab::Recent,
            cache: PlaceCache::default(),
            endpoints: Endpoints::default(),
            api_override: None,
            tx,
            rx,
            jobs: 0,
            lists: HashMap::new(),
            groups: None,
            group_sel: None,
            places: HashMap::new(),
            icons: HashMap::new(),
            icon_images: Vec::new(),
            icons_asked: HashSet::new(),
            expanded: HashSet::new(),
            versions_of: None,
            versions: HashMap::new(),
            version_input: String::new(),
            url_input: String::new(),
            url_error: None,
            opened: None,
            open_error: None,
            live: None,
            join: None,
            open_cancelled: 0,
            live_origin: None,
            status: None,
            conflict: None,
            conflict_from_dialog: false,
            save_pending: false,
            upload_mode: None,
            upload_result: None,
            save_error: None,
            last_saved: None,
            window_title: String::new(),
            open_when_ready: None,
            confirm_copy_save: None,
            picker_when_ready: None,
            opening: 0,
            play_when_loaded: None,
            ended_live: None,
            live_reconnect: None,
            tc_confirm: None,
            tc_risk_accepted: std::env::var_os("RUSTUDIO_TC_SKIP_WARNING").is_some()
                || tc_warning_persisted(),
            tc_dont_show_again: false,
        }
    }

    pub fn busy(&self) -> bool {
        self.jobs > 0 || self.live.as_ref().is_some_and(|v| v.document_id.is_none())
    }

    /// The API for a job: the session's (a downloader copy, so the account
    /// lock isn't held), or the self-test's mock.
    pub(crate) fn factory(&self, client: Option<rustudio_core::assets::SharedClient>) -> ApiFactory {
        if let Some(f) = &self.api_override {
            return f.clone();
        }
        let ep = self.endpoints.clone();
        Arc::new(move || {
            let session = {
                let g = client.as_ref()?.lock().ok()?;
                g.as_ref()?.session.downloader()
            };
            Some(CloudApi::new(session, ep.clone(), None))
        })
    }

    fn spawn(
        &mut self,
        api: ApiFactory,
        f: impl FnOnce(Option<CloudApi>, &Sender<Msg>) + Send + 'static,
    ) {
        self.jobs += 1;
        let tx = self.tx.clone();
        std::thread::spawn(move || {
            f(api(), &tx);
            let _ = tx.send(Msg::Done);
        });
    }

    fn signed_out() -> String {
        "signed out: sign in to list experiences (Recent places cached on this computer still open)".into()
    }

    /// Drops the lists of the previous account (account switch).
    pub fn forget_lists(&mut self) {
        self.lists.clear();
        self.groups = None;
        self.group_sel = None;
        self.places.clear();
        self.versions.clear();
        self.versions_of = None;
        self.expanded.clear();
    }

    /// Fills the open tab's list (and Recent's icons).
    pub fn refresh(&mut self, client: Option<rustudio_core::assets::SharedClient>, tab: PickerTab) {
        let api = self.factory(client);
        match tab {
            PickerTab::Recent => {
                let ids: Vec<u64> = self.cache.recent().iter().map(|r| r.origin.universe_id).collect();
                self.request_icons(api, ids);
            }
            PickerTab::Mine => self.reset_list(api, ExperienceSource::Mine),
            PickerTab::Shared => self.reset_list(api, ExperienceSource::Shared),
            PickerTab::Groups => {
                self.groups = Some(Ok(Vec::new()));
                self.spawn(api, |a, tx| {
                    let r = a.ok_or_else(Self::signed_out).and_then(|a| a.groups_with_roles().map_err(|e| e.0));
                    let _ = tx.send(Msg::Groups(r));
                });
            }
        }
    }

    fn load_group(&mut self, client: Option<rustudio_core::assets::SharedClient>, group: u64) {
        let api = self.factory(client);
        self.reset_list(api, ExperienceSource::Group(group));
    }

    /// Starts a list again from its first page.
    fn reset_list(&mut self, api: ApiFactory, src: ExperienceSource) {
        self.lists.insert(src, Paged::fresh());
        self.load_page(api, src);
    }

    /// Asks for a list's next page, unless one is on its way or there are no more.
    fn load_page(&mut self, api: ApiFactory, src: ExperienceSource) {
        let Some(page) = self.lists.get_mut(&src).and_then(Paged::next_page) else { return };
        self.spawn(api, move |a, tx| {
            let r = a
                .ok_or_else(Self::signed_out)
                .and_then(|a| a.experiences_page(src, page, 25).map_err(|e| e.0));
            let _ = tx.send(Msg::Page(src, page, r));
        });
    }

    fn load_places(&mut self, client: Option<rustudio_core::assets::SharedClient>, universe: u64) {
        self.places.insert(universe, Ok(Vec::new()));
        self.spawn(self.factory(client), move |a, tx| {
            let r = a.ok_or_else(Self::signed_out).and_then(|a| a.places(universe).map_err(|e| e.0));
            let _ = tx.send(Msg::Places(universe, r));
        });
    }

    fn load_versions(&mut self, client: Option<rustudio_core::assets::SharedClient>, place: u64) {
        self.versions.insert(place, Ok(Vec::new()));
        self.spawn(self.factory(client), move |a, tx| {
            let r = a.ok_or_else(Self::signed_out).and_then(|a| a.versions(place).map_err(|e| e.0));
            let _ = tx.send(Msg::Versions(place, r));
        });
    }

    /// A loaded experience icon.
    pub fn icon(&self, universe: u64) -> Option<egui::TextureHandle> {
        self.icons.get(&universe).cloned()
    }

    /// Ends the live session (its worker stops).
    pub fn drop_live(&mut self) {
        self.live = None;
    }

    /// Opens still waiting on their worker are ignored when they answer.
    pub fn cancel_open(&mut self) {
        self.open_cancelled = self.opening;
    }

    pub fn request_experience_icons(&mut self, client: Option<rustudio_core::assets::SharedClient>, ids: Vec<u64>) {
        self.request_icons(self.factory(client), ids);
    }

    /// Experience icons from thumbnails.roblox.com, each once.
    fn request_icons(&mut self, api: ApiFactory, ids: Vec<u64>) {
        let ids: Vec<u64> = ids.into_iter().filter(|i| self.icons_asked.insert(*i)).collect();
        if ids.is_empty() {
            return;
        }
        self.spawn(api, move |a, tx| {
            let Some(a) = a else { return };
            let Ok(urls) = a.icon_urls(&ids) else { return };
            for (id, url) in urls {
                let Ok(bytes) = a.image(&url) else { continue };
                let Ok(img) = image::load_from_memory(&bytes) else { continue };
                let img = img.thumbnail(150, 150).to_rgba8();
                let size = [img.width() as usize, img.height() as usize];
                let _ = tx.send(Msg::Icon(id, egui::ColorImage::from_rgba_unmultiplied(size, img.as_raw())));
            }
        });
    }

    /// Opens a place as Studio does: its universe's Team Create status
    /// first; Team Create on means joining the live session
    /// ([`Editor::open_team_create`]) unless `as_copy` asks for a local copy
    /// of the last saved version. Otherwise the latest version (or
    /// `version`) downloads; the cached copy when Roblox can't be asked.
    pub fn start_open(
        &mut self,
        client: Option<rustudio_core::assets::SharedClient>,
        place: u64,
        version: Option<u64>,
        as_copy: bool,
    ) {
        self.open_error = None;
        self.opening += 1;
        self.join = Some(crate::join_ui::JoinProgress::new(place));
        let cache = self.cache.clone();
        self.spawn(self.factory(client), move |a, tx| {
            let what = match version {
                Some(v) => format!("place {place} version {v}"),
                None => format!("place {place}"),
            };
            let _ = tx.send(Msg::Log(Level::Info, format!("Opening {what} from Roblox…")));
            // A cached Team Create place opens as a copy: the live session
            // can't be what's on disk.
            let from_cache = |why: String| -> Option<Opened> {
                let (mut origin, bytes, path) = cache.load(place, version)?;
                origin.local_copy = as_copy || origin.team_create == Some(true);
                Some(Opened {
                    origin,
                    bytes,
                    offline: Some(why),
                    cache_file: Some(path),
                })
            };
            let Some(a) = a else {
                let msg = match from_cache("signed out".into()) {
                    Some(o) => Msg::Opened(Box::new(o)),
                    None => Msg::OpenFailed(format!("Could not open {what}: {}", Self::signed_out())),
                };
                let _ = tx.send(msg);
                return;
            };
            let refused = |e: &str| e.contains("won't give") || e.contains("has no place");
            let mut origin = match a.resolve(place) {
                Ok(o) => o,
                Err(e) => {
                    let msg = match (!refused(&e.0)).then(|| from_cache(e.0.clone())).flatten() {
                        Some(o) => Msg::Opened(Box::new(o)),
                        None => Msg::OpenFailed(format!("Could not open {what}: {e}")),
                    };
                    let _ = tx.send(msg);
                    return;
                }
            };
            let mut st = a.team_create(origin.universe_id);
            st.enabled = st.enabled.or(origin.team_create);
            origin.team_create = st.enabled;
            let _ = tx.send(Msg::Status(origin.universe_id, st.clone()));
            if open_mode(st.enabled, as_copy) == OpenMode::JoinTeamCreate {
                // Live Team Create sessions count as opened too.
                let _ = cache.remember(&origin);
                let _ = tx.send(Msg::TeamCreateOn(Box::new(origin)));
                return;
            }
            origin.local_copy = as_copy && st.enabled == Some(true);
            let opened = match a.download(place, version) {
                Ok((bytes, v)) => {
                    origin.version = v;
                    let cache_file = cache.store(&origin, &bytes).ok();
                    Opened {
                        origin,
                        bytes,
                        offline: None,
                        cache_file,
                    }
                }
                Err(e) => {
                    // Roblox refused (no access, no such place): say so. A
                    // network failure falls back to the cache.
                    match (!refused(&e.0)).then(|| from_cache(e.0.clone())).flatten() {
                        Some(o) => o,
                        None => {
                            let _ = tx.send(Msg::OpenFailed(format!("Could not open {what}: {e}")));
                            return;
                        }
                    }
                }
            };
            let _ = cache.remember(&opened.origin);
            let _ = tx.send(Msg::Opened(Box::new(opened)));
        });
    }

    /// Saves the open cloud document as a new version (Saved or
    /// Published), serializing the submitted snapshot on the save worker.
    fn start_save(
        &mut self,
        client: Option<rustudio_core::assets::SharedClient>,
        doc: &Document,
        mut job: SaveJob,
        overwrite: bool,
    ) {
        self.save_error = None;
        self.conflict = None;
        self.save_pending = true;
        let (dom, roots) = doc.save_snapshot();
        let avatar_type = (job.vt == VersionType::Published)
            .then(|| doc.explicit_avatar_type())
            .flatten();
        let cache = self.cache.clone();
        self.spawn(self.factory(client), move |api, tx| {
            let result = (|| {
                let mut api = api.ok_or_else(|| "Sign in to save or publish places to Roblox".to_owned())?;
                api.session = api.session.with_timeout(std::time::Duration::from_secs(20));
                // Studio compresses uploaded place chunks with zstd
                // (DFFlagStudioZstdPlaceUploadCompressionRollout).
                let mut bytes = Vec::new();
                rbx_binary::Serializer::new()
                    .compression_type(rbx_binary::CompressionType::Zstd)
                    .serialize(&mut bytes, &dom, &roots)
                    .map_err(|err| format!("Could not encode the place: {err}"))?;
                let (mut origin, outcome) = if let Some(origin) = job.origin.take() {
                    let outcome = api.save_place(&origin, &bytes, false, job.vt, overwrite)
                        .map_err(|err| err.0)?;
                    (origin, outcome)
                } else {
                    let mut origin = api.resolve(job.place).map_err(|err| err.0)?;
                    if origin.universe_id != job.universe {
                        return Err("The selected place belongs to a different universe".into());
                    }
                    origin.local_copy = origin.team_create == Some(true);
                    let version = api.upload_place(job.universe, job.place, &bytes, false, job.vt)
                        .map_err(|err| err.0)?;
                    (origin, SaveOutcome::Saved { version })
                };
                if let SaveOutcome::Saved { version } = outcome {
                    if let Some(av) = avatar_type {
                        if let Err(err) = api.set_universe_avatar_type(origin.universe_id, av) {
                            let _ = tx.send(Msg::Log(
                                Level::Warn,
                                format!("Place published, but could not update experience Avatar Type: {err}"),
                            ));
                        }
                    }
                    origin.version = version;
                    let _ = cache.store(&origin, &bytes);
                    let _ = cache.remember(&origin);
                    job.origin = Some(origin);
                }
                Ok(outcome)
            })();
            let _ = tx.send(Msg::SaveFinished(job, result));
        });
    }

    pub fn take_opened(&mut self) -> Option<Opened> {
        self.opened.take()
    }
}

impl Editor {
    /// The editor's side of the cloud jobs, once a frame.
    pub fn cloud_poll(&mut self, ctx: &egui::Context) {
        let checked = !matches!(self.game.account.state, crate::account_ui::SessionState::Checking(_));
        if checked {
            if let Some((p, v, copy)) = self.cloud.open_when_ready.take() {
                self.perform_open_cloud(p, v, copy);
            }
            if let Some(tab) = self.cloud.picker_when_ready.take() {
                self.cloud.open = true;
                self.cloud.tab = tab;
                let client = self.game.account.shared_client();
                self.cloud.refresh(client, tab);
            }
        }
        while let Ok(m) = self.cloud.rx.try_recv() {
            match m {
                Msg::Log(l, t) => self.push_log(l, t),
                Msg::Page(src, page, r) => {
                    if let Some(p) = self.cloud.lists.get_mut(&src) {
                        p.arrived(page, r);
                    }
                }
                Msg::Groups(r) => {
                    if let Ok(g) = &r {
                        crate::group_icons::request(ctx, &self.cloud.endpoints.thumbnails, g.iter().map(|g| g.id));
                        if self.cloud.group_sel.is_none() {
                            self.cloud.group_sel = g.first().map(|g| g.id);
                        }
                    }
                    self.cloud.groups = Some(r);
                }
                Msg::Places(u, r) => {
                    self.cloud.places.insert(u, r);
                }
                Msg::Icon(u, img) => self.cloud.icon_images.push((u, img)),
                Msg::Versions(p, r) => {
                    self.cloud.versions.insert(p, r);
                }
                Msg::Opened(_) | Msg::TeamCreateOn(_) | Msg::OpenFailed(_) if self.cloud.open_cancelled > 0 => {
                    self.cloud.open_cancelled -= 1;
                    self.cloud.opening = self.cloud.opening.saturating_sub(1);
                }
                Msg::Opened(o) => {
                    self.cloud.opening = self.cloud.opening.saturating_sub(1);
                    self.cloud.opened = Some(*o);
                    self.cloud.join = None;
                }
                Msg::TeamCreateOn(o) => {
                    self.cloud.opening = self.cloud.opening.saturating_sub(1);
                    if !self.cloud.tc_risk_accepted {
                        self.cloud.join = None;
                        self.cloud.tc_confirm = Some(*o);
                    } else {
                        self.begin_team_create_join(*o);
                    }
                }
                Msg::OpenFailed(e) => {
                    self.cloud.opening = self.cloud.opening.saturating_sub(1);
                    if let Some(j) = self.cloud.join.as_mut() {
                        j.fail(e.clone());
                    }
                    self.error(e.clone());
                    self.cloud.open_error = Some(e);
                }
                Msg::Status(u, st) => {
                    if self.game.doc.cloud.as_ref().is_some_and(|o| o.universe_id == u) {
                        let line = st.describe();
                        if st.enabled == Some(true) || st.can_edit() == Some(false) {
                            self.warn(line);
                        } else {
                            self.info(line);
                        }
                    }
                    self.cloud.status = Some((u, st));
                }
                Msg::SaveFinished(job, result) => {
                    self.finish_cloud_save(job, result);
                    ctx.request_repaint();
                }
                Msg::Done => self.cloud.jobs = self.cloud.jobs.saturating_sub(1),
            }
        }
        if self.cloud.save_pending {
            ctx.request_repaint_after(std::time::Duration::from_millis(50));
        }
        for (u, img) in std::mem::take(&mut self.cloud.icon_images) {
            let tex = ctx.load_texture(format!("experience-icon-{u}"), img, egui::TextureOptions::LINEAR);
            self.cloud.icons.insert(u, tex);
        }
        if let Some(o) = self.cloud.take_opened() {
            self.set_cloud_document(o);
        }
        self.game.extra_adorn.clear();
        self.game.extra_highlights.clear();
        // The editor's own 3D overlays for this frame (the attachment widget;
        // Team Create cameras add theirs below).
        if !self.game.is_playing() && !self.clean_view {
            self.collect_attachment_gizmos();
        } else {
            self.adorn_picks.clear();
        }
        self.cloud.collaborator_labels.clear();
        self.poll_live_team_create(ctx);
        self.collect_debug_collaborators();
        if self.cloud.jobs == 0 {
            self.cloud.opening = 0;
        }
        if !self.place_loading() {
            if let Some(mode) = self.cloud.play_when_loaded.take() {
                self.start_play(mode);
            }
        }
        // The window title, as Studio's: the place's name.
        let dirty = if self.game.doc.dirty() { " •" } else { "" };
        let title = format!("{}{dirty} - rustudio", if self.game.doc.title.is_empty() { "Untitled" } else { &self.game.doc.title });
        if title != self.cloud.window_title {
            ctx.send_viewport_cmd(egui::ViewportCommand::Title(title.clone()));
            self.cloud.window_title = title;
        }
    }

    fn set_cloud_document(&mut self, o: Opened) {
        let Opened { origin, bytes, offline, cache_file } = o;
        let title = if origin.local_copy {
            format!("{} (local copy)", origin.name)
        } else {
            origin.name.clone()
        };
        match Document::from_place_bytes(&bytes, title) {
            Ok(mut d) => {
                let root = d.dom.root_ref();
                if let Some(i) = d.dom.get_by_ref_mut(root) {
                    use rbx_dom_weak::{types::{Enum, Variant}, ustr};
                    i.properties.insert(ustr("PlaceId"), Variant::Int64(origin.place_id as i64));
                    i.properties.insert(ustr("GameId"), Variant::Int64(origin.universe_id as i64));
                    i.properties.insert(ustr("CreatorId"), Variant::Int64(origin.creator_id as i64));
                    i.properties.insert(
                        ustr("CreatorType"),
                        Variant::Enum(Enum::from_u32(origin.creator_type.enum_value())),
                    );
                    i.properties.insert(ustr("PlaceVersion"), Variant::Int32(origin.version as i32));
                }
                d.cloud = Some(origin.clone());
                let n = d.dom.descendants().count();
                self.set_document(d);
                self.cloud.open = false;
                if self.cloud.status.as_ref().is_some_and(|(u, _)| *u != origin.universe_id) {
                    self.cloud.status = None;
                }
                self.info(format!(
                    "Opened {} from Roblox: place {} version {} of {} (universe {}, by {}), {n} instances",
                    origin.name,
                    origin.place_id,
                    origin.version,
                    origin.experience,
                    origin.universe_id,
                    origin.creator_label()
                ));
                if origin.local_copy {
                    self.warn(format!(
                        "This is a local copy of {}'s last saved version (Team Create is on; others may be editing it live). {} saves it to a file; File > Save to Roblox asks first",
                        origin.experience,
                        crate::studio_ui::shortcut_label("Ctrl+S")
                    ));
                }
                if let Some(why) = offline {
                    self.warn(format!(
                        "Roblox couldn't be asked ({why}): this is the copy cached at {}; saving checks Roblox's version first",
                        cache_file.map(|p| p.display().to_string()).unwrap_or_default()
                    ));
                }
            }
            Err(e) => {
                let msg = format!("Place {} was downloaded but could not be read: {e}", origin.place_id);
                self.error(msg.clone());
                self.cloud.open_error = Some(msg);
            }
        }
    }

    /// Opens a place from Roblox (after the unsaved-changes question);
    /// `as_copy`: a local copy of a Team Create place.
    pub fn open_cloud(&mut self, place: u64, version: Option<u64>, as_copy: bool) {
        rustudio_account::session::set_place_context(place);
        self.request(PendingAction::OpenCloud(place, version, as_copy));
    }

    pub fn perform_open_cloud(&mut self, place: u64, version: Option<u64>, as_copy: bool) {
        let client = self.game.account.shared_client();
        self.cloud.start_open(client, place, version, as_copy);
    }

    /// Join the server's live DataModel, with network work on its own thread.
    pub fn open_team_create(&mut self, universe: u64, place: u64) {
        rustudio_account::session::set_place_context(place);
        if self.cloud.join.is_none() {
            let mut j = crate::join_ui::JoinProgress::new(place);
            j.found(universe, "", "");
            self.cloud.join = Some(j);
        }
        match rustudio_net::live::LiveSession::connect(universe, place) {
            Ok(session) => {
                self.cloud.open_error = None;
                self.cloud.live = Some(LiveView {
                    session, model: rustudio_net::model::LiveModel::new(),
                    origin: self.cloud.live_origin.take(), place, universe, document_id: None, requested_document_id: self.game.doc.id,
                    owner_user: None, own_player: None, publish_service: None, save_pending: None, sync_failed: false, backlogged: false, drafts: crate::live_drafts::DraftStore::for_place(place), script_service: None, version_control_service: None, remote_cursor_service: None, collaborators_service: None, script_configuration_sent: false, next_script_request: 1, script_commits: HashMap::new(), live_ot_sessions: HashMap::new(), ot_by_session_id: HashMap::new(), next_ot_session_id: 1, remote_cursors: HashMap::new(), vc_script_editors: HashMap::new(), vc_editing_scripts: HashSet::new(), last_collab_status: None, last_remote_cursor_sent: HashMap::new(), deleted_drafts: HashMap::new(),
                    last_presence: std::time::Instant::now(), last_camera: None, labels: HashMap::new(), deleted: HashMap::new(), sent: Default::default(), unsynced: Vec::new(), collaborators: HashSet::new(), players: HashMap::new(), selections: HashMap::new(), last_selection: None, last_activity: std::time::Instant::now(), last_active: None, saved_terrain: None, terrain_lods: HashMap::new(),
                });
                self.info(format!("Joining live Team Create place {place}…"));
            }
            Err(e) => {
                if let Some(j) = self.cloud.join.as_mut() { j.fail(e.to_string()); }
                self.error(e.to_string()); self.cloud.open_error = Some(e.to_string());
            }
        }
    }

    /// (universe, place) of the live Team Create session this document is.
    /// A Team Create join is under way and its DataModel isn't loaded yet.
    pub fn live_join_pending(&self)->bool { self.cloud.live.as_ref().is_some_and(|l| l.document_id.is_none()) }
    /// A place being opened isn't the document yet: an open waiting for the
    /// session, downloading, unread, or
    /// a live join before its DataModel is in. Its PlaceId / GameId (set at
    /// Play from the document's origin) aren't known until then.
    pub fn place_loading(&self)->bool {
        self.cloud.open_when_ready.is_some()
            || self.cloud.opening > 0
            || self.cloud.opened.is_some()
            || self.live_join_pending()
    }
    /// Play asked for while [`Self::place_loading`]: held until the place is in.
    /// True when it was held.
    pub fn defer_play_until_loaded(&mut self, mode: rustudio_engine::runtime::RunMode)->bool {
        if !self.place_loading() { return false; }
        if self.cloud.play_when_loaded.replace(mode).is_none() {
            self.info("Play starts once the place has finished loading".to_string());
        }
        true
    }
    pub fn live_team_create_ids(&self)->Option<(u64,u64)> {
        self.cloud.live.as_ref().filter(|l|l.document_id==Some(self.game.doc.id)).map(|l|(l.universe,l.place))
    }

    /// A Team Create session is open (joining or joined).
    pub fn live_session_open(&self)->bool { self.cloud.live.is_some() }

    /// Gracefully closes any active live Team Create session (sending QUIC
    /// CONNECTION_CLOSE and flushing pending script drafts) before exit.
    pub fn disconnect_live_session(&mut self) {
        self.cloud.live = None;
    }

    pub fn live_team_create_place(&self)->Option<u64> {
        self.cloud.live.as_ref().filter(|l|l.document_id==Some(self.game.doc.id)).map(|l|l.place)
    }

    pub fn live_script_has_draft(&self,reference:rbx_types::Ref)->Option<bool> {
        let live=self.cloud.live.as_ref().filter(|l|l.document_id==Some(self.game.doc.id))?;
        let id=live.model.server_id(reference)?;
        Some(live.drafts.get(id).is_some())
    }

    /// Reads `StudioData.EnableScriptCollabByDefaultOnLoad` from the open place
    /// (`false` by default, matching Roblox Studio's Live Scripting default).
    pub fn studio_data_collab_editing_enabled(&self) -> bool {
        let root = self.game.doc.dom.root();
        for &child in root.children() {
            if let Some(inst) = self.game.doc.dom.get_by_ref(child) {
                if inst.class.as_str() == "StudioData" {
                    return matches!(
                        inst.properties.get(&rbx_dom_weak::ustr("EnableScriptCollabByDefaultOnLoad")),
                        Some(rbx_types::Variant::Bool(true))
                    );
                }
            }
        }
        false
    }

    /// Sets `StudioData.EnableScriptCollabByDefaultOnLoad` (creating `StudioData`
    /// under `DataModel` if missing) so the setting replicates and persists.
    pub fn set_studio_data_collab_editing_enabled(&mut self, enabled: bool) {
        let root_ref = self.game.doc.dom.root_ref();
        let studio_data_ref = self
            .game
            .doc
            .dom
            .root()
            .children()
            .iter()
            .copied()
            .find(|&c| {
                self.game
                    .doc
                    .dom
                    .get_by_ref(c)
                    .is_some_and(|i| i.class.as_str() == "StudioData")
            });
        let target = match studio_data_ref {
            Some(r) => r,
            None => self.game.doc.insert(
                root_ref,
                rbx_dom_weak::InstanceBuilder::new("StudioData").with_name("StudioData"),
            ),
        };
        let mut updates = vec![(
            target,
            rbx_dom_weak::ustr("EnableScriptCollabByDefaultOnLoad"),
            rbx_types::Variant::Bool(enabled),
        )];
        if let Some(vc_ref) = self.game.doc.dom.root().children().iter().copied().find(|&c| {
            self.game
                .doc
                .dom
                .get_by_ref(c)
                .is_some_and(|i| i.class.as_str() == "VersionControlService")
        }) {
            updates.push((
                vc_ref,
                rbx_dom_weak::ustr("ScriptCollabEnabled"),
                rbx_types::Variant::Bool(enabled),
            ));
        }
        self.game
            .doc
            .set_props("Toggle Collaborative Editing", updates, None);
        if enabled {
            self.info(
                "Collaborative Editing (Script Drafts) enabled: script edits stay as private drafts until committed.",
            );
        } else {
            self.info(
                "Live Scripting enabled: script edits sync immediately in Team Create.",
            );
        }
    }

    /// Effective Collaborative Editing (Drafts) mode for the current Team Create
    /// session, following Roblox Studio's precedence:
    /// 1. `VersionControlService.ScriptCollabEnabled` (runtime replicated),
    /// 2. `LiveScriptingService.ServerLiveEditingMode` (`1 = Live`, `2 = Drafts`),
    /// 3. `StudioData.EnableScriptCollabByDefaultOnLoad` (default `false` = Live Scripting).
    pub fn live_collab_editing_enabled(&self) -> bool {
        let root = self.game.doc.dom.root();
        let mut server_mode: Option<u32> = None;
        for &child in root.children() {
            let Some(inst) = self.game.doc.dom.get_by_ref(child) else {
                continue;
            };
            match inst.class.as_str() {
                "VersionControlService" => {
                    if let Some(rbx_types::Variant::Bool(b)) =
                        inst.properties.get(&rbx_dom_weak::ustr("ScriptCollabEnabled"))
                    {
                        return *b;
                    }
                }
                "LiveScriptingService" => {
                    if let Some(rbx_types::Variant::Enum(e)) =
                        inst.properties.get(&rbx_dom_weak::ustr("ServerLiveEditingMode"))
                    {
                        server_mode = Some(e.to_u32());
                    }
                }
                _ => {}
            }
        }
        match server_mode {
            Some(1) => false,
            Some(2) => true,
            _ => self.studio_data_collab_editing_enabled(),
        }
    }

    /// Live QUIC round-trip time in milliseconds, when connected.
    pub fn live_rtt_ms(&self) -> Option<u32> {
        let live = self
            .cloud
            .live
            .as_ref()
            .filter(|l| l.document_id == Some(self.game.doc.id))?;
        live.session.rtt_ms().filter(|&ms| ms > 0)
    }

    /// Resolves a peer's Collaborator display color `[r, g, b]` in `0..=1` by UserId.
    fn collaborator_color_for_user(&self, live: &LiveView, user_id: u64) -> [f32; 3] {
        for &r in &live.collaborators {
            let Some(inst) = self.game.doc.dom.get_by_ref(r) else {
                continue;
            };
            let uid = match inst.properties.get(&rbx_dom_weak::ustr("UserId")) {
                Some(rbx_types::Variant::Int64(v)) if *v > 0 => Some(*v as u64),
                Some(rbx_types::Variant::Int32(v)) if *v > 0 => Some(*v as u64),
                _ => None,
            };
            if uid == Some(user_id) {
                if let Some(rbx_types::Variant::Color3(c)) =
                    inst.properties.get(&rbx_dom_weak::ustr("CollaboratorColor3"))
                {
                    return [c.r, c.g, c.b];
                }
            }
        }
        const FALLBACK: [[f32; 3]; 6] = [
            [0.31, 0.75, 1.00],
            [0.98, 0.56, 0.25],
            [0.40, 0.85, 0.52],
            [0.85, 0.45, 0.96],
            [0.97, 0.78, 0.26],
            [0.96, 0.40, 0.52],
        ];
        FALLBACK[(user_id as usize) % FALLBACK.len()]
    }

    /// Returns `(peer_name, peer_color_rgb)` if an active remote collaborator
    /// currently has `reference` selected (used by Explorer row highlights).
    pub fn live_peer_selecting(&self, reference: rbx_types::Ref) -> Option<(String, [f32; 3])> {
        if let Ok(spec) = std::env::var("RUSTUDIO_DEBUG_COLLABORATORS") {
            if !spec.trim().is_empty() {
                if let Some(inst) = self.game.doc.dom.get_by_ref(reference) {
                    for raw in spec.split(';') {
                        let p: Vec<&str> = raw.split(',').map(str::trim).collect();
                        if p.len() >= 11 && !p[10].is_empty() && p[10] == inst.name {
                            let idle = p.get(9).is_some_and(|v| matches!(*v, "1" | "true" | "idle"));
                            if !idle {
                                if let (Ok(r), Ok(g), Ok(b)) =
                                    (p[6].parse::<f32>(), p[7].parse::<f32>(), p[8].parse::<f32>())
                                {
                                    return Some((p[0].to_string(), [r, g, b]));
                                }
                            }
                        }
                    }
                }
            }
        }
        let live = self
            .cloud
            .live
            .as_ref()
            .filter(|l| l.document_id == Some(self.game.doc.id))?;
        let sid = live.model.server_id(reference)?;
        for (&pid, sel) in &live.selections {
            if Some(pid) == live.own_player || !sel.contains(&sid) {
                continue;
            }
            let uid = live.players.get(&pid).copied().unwrap_or(0);
            if Some(uid) == live.owner_user {
                continue;
            }
            let player_inst = live
                .model
                .reference(pid)
                .and_then(|r| self.game.doc.dom.get_by_ref(r));
            if player_inst.is_some_and(|p| {
                matches!(
                    p.properties.get(&rbx_dom_weak::ustr("CloudEditPlayerActive")),
                    Some(rbx_types::Variant::Bool(false))
                )
            }) {
                continue;
            }
            let name = player_inst
                .map(|p| p.name.clone())
                .unwrap_or_else(|| format!("Collaborator {uid}"));
            let color = self.collaborator_color_for_user(live, uid);
            return Some((name, color));
        }
        None
    }

    /// Remote collaborators' cursor/selection overlays for an open script tab.
    pub fn live_script_remote_cursors(
        &self,
        reference: rbx_types::Ref,
    ) -> Vec<(String, [f32; 3], Vec<rustudio_net::jupiter::CursorSpan>)> {
        if let Ok(spec) = std::env::var("RUSTUDIO_DEBUG_REMOTE_CURSORS") {
            if !spec.trim().is_empty() {
                let mut debug_out = Vec::new();
                for raw in spec.split(';') {
                    let p: Vec<&str> = raw.split(',').map(str::trim).collect();
                    if p.len() < 8 {
                        continue;
                    }
                    if let (Ok(r), Ok(g), Ok(b), Ok(al), Ok(ac), Ok(pl), Ok(pc)) = (
                        p[1].parse::<f32>(),
                        p[2].parse::<f32>(),
                        p[3].parse::<f32>(),
                        p[4].parse::<usize>(),
                        p[5].parse::<usize>(),
                        p[6].parse::<usize>(),
                        p[7].parse::<usize>(),
                    ) {
                        debug_out.push((
                            p[0].to_string(),
                            [r, g, b],
                            vec![rustudio_net::jupiter::CursorSpan {
                                anchor_line: al,
                                anchor_col: ac,
                                pos_line: pl,
                                pos_col: pc,
                            }],
                        ));
                    }
                }
                if !debug_out.is_empty() {
                    return debug_out;
                }
            }
        }
        let Some(live) = self
            .cloud
            .live
            .as_ref()
            .filter(|l| l.document_id == Some(self.game.doc.id))
        else {
            return Vec::new();
        };
        let Some(list) = live.remote_cursors.get(&reference) else {
            return Vec::new();
        };
        let own_last = live.last_remote_cursor_sent.get(&reference).map(|(k, _)| *k);
        let mut out = Vec::new();
        for uc in list {
            if uc.cursors.is_empty() {
                continue;
            }
            let uid = uc.owner_user_id.max(0) as u64;
            if uid > 0 && Some(uid) == live.owner_user {
                let matches_own = uc.cursors.first().is_some_and(|c| {
                    own_last == Some((c.anchor_line, c.anchor_col, c.pos_line, c.pos_col))
                });
                if matches_own {
                    continue;
                }
            }
            let name = if !uc.player_name.is_empty() {
                uc.player_name.clone()
            } else {
                format!("User {uid}")
            };
            let color = self.collaborator_color_for_user(live, uid);
            out.push((name, color, uc.cursors.clone()));
        }
        out
    }

    fn send_collab_status(live: &mut LiveView, status: u32) {
        if live.last_collab_status == Some(status) {
            return;
        }
        let (Some(svc), Some(user_id)) = (live.collaborators_service, live.owner_user) else {
            return;
        };
        let args = rustudio_net::scripts::collaborator_status_request(user_id as i64, status);
        if live
            .session
            .send_event(
                svc,
                "CollaboratorsService".into(),
                "CollaboratorStatusUpdateRequestedSignal".into(),
                args,
            )
            .is_ok()
        {
            live.last_collab_status = Some(status);
        }
    }

    fn ensure_live_scripting_config_sent(live: &mut LiveView) -> Result<(), String> {
        if !live.script_configuration_sent {
            if let Some(service) = live.script_service {
                live.session
                    .send_event(
                        service,
                        "LiveScriptingService".into(),
                        "LiveEditingClientConfiguration".into(),
                        vec![rustudio_net::scripts::client_configuration()],
                    )
                    .map_err(|e| e.to_string())?;
                live.script_configuration_sent = true;
            }
        }
        Ok(())
    }

    /// Registers an open script tab with `LiveScriptingService` (Jupiter OT) or
    /// `VersionControlService` (Drafts), plus `RemoteCursorService` and collaborator status.
    pub fn live_script_opened(&mut self, reference: rbx_types::Ref) {
        let collab_editing = self.live_collab_editing_enabled();
        let Some((guid, current_source)) = self.game.doc.dom.get_by_ref(reference).and_then(|i| {
            if !matches!(i.class.as_str(), "Script" | "LocalScript" | "ModuleScript") {
                return None;
            }
            let guid = match i.properties.get(&rbx_dom_weak::ustr("ScriptGuid")) {
                Some(rbx_types::Variant::String(g)) if !g.is_empty() => g.clone(),
                _ => return None,
            };
            let src = match i.properties.get(&rbx_dom_weak::ustr("Source")) {
                Some(rbx_types::Variant::String(s)) => s.clone(),
                _ => String::new(),
            };
            Some((guid, src))
        }) else {
            return;
        };
        let Some(live) = self
            .cloud
            .live
            .as_mut()
            .filter(|l| l.document_id == Some(self.game.doc.id))
        else {
            return;
        };
        let Some(_server_id) = live.model.server_id(reference) else {
            return;
        };
        if !collab_editing {
            if !live.live_ot_sessions.contains_key(&reference) {
                if let Some(service) = live.script_service {
                    if Self::ensure_live_scripting_config_sent(live).is_ok() {
                        let sid = live.next_ot_session_id;
                        live.next_ot_session_id = live.next_ot_session_id.saturating_add(1);
                        let mut client =
                            rustudio_net::jupiter::JupiterClient::new(sid, guid.clone());
                        client.text = current_source;
                        if live
                            .session
                            .send_event(
                                service,
                                "LiveScriptingService".into(),
                                "BeginEdit".into(),
                                rustudio_net::scripts::begin_edit(i64::from(sid), &guid),
                            )
                            .is_ok()
                        {
                            live.ot_by_session_id.insert(sid, reference);
                            live.live_ot_sessions.insert(reference, client);
                        }
                    }
                }
                if let Some(rcs) = live.remote_cursor_service {
                    let _ = live.session.send_event(
                        rcs,
                        "RemoteCursorService".into(),
                        "RequestAllRemoteCursorPositionForScript".into(),
                        rustudio_net::scripts::remote_cursor_request_all(&guid),
                    );
                }
            }
            Self::send_collab_status(live, 2);
        } else {
            if live.vc_editing_scripts.insert(guid.clone()) {
                if let Some(vc) = live.version_control_service {
                    let _ = live.session.send_event(
                        vc,
                        "VersionControlService".into(),
                        "ScriptStartEdit".into(),
                        rustudio_net::scripts::version_control_start_edit(&guid),
                    );
                }
            }
            Self::send_collab_status(live, 3);
        }
    }

    /// Ends live scripting / draft editing notifications when a script tab closes.
    pub fn live_script_closed(&mut self, reference: rbx_types::Ref) {
        let guid = self.game.doc.dom.get_by_ref(reference).and_then(|i| {
            match i.properties.get(&rbx_dom_weak::ustr("ScriptGuid")) {
                Some(rbx_types::Variant::String(g)) if !g.is_empty() => Some(g.clone()),
                _ => None,
            }
        });
        let Some(live) = self
            .cloud
            .live
            .as_mut()
            .filter(|l| l.document_id == Some(self.game.doc.id))
        else {
            return;
        };
        if let Some(client) = live.live_ot_sessions.remove(&reference) {
            live.ot_by_session_id.remove(&client.session_id);
            live.remote_cursors.remove(&reference);
            live.last_remote_cursor_sent.remove(&reference);
            if let Some(rcs) = live.remote_cursor_service {
                let clear_payload =
                    rustudio_net::jupiter::encode_remote_cursor(&[], client.timestamps());
                let _ = live.session.send_event(
                    rcs,
                    "RemoteCursorService".into(),
                    "UpdateClientRemoteCursorPosition".into(),
                    rustudio_net::scripts::remote_cursor_update(&client.script_guid, clear_payload),
                );
            }
            if let Some(service) = live.script_service {
                let _ = live.session.send_event(
                    service,
                    "LiveScriptingService".into(),
                    "EndEdit".into(),
                    rustudio_net::scripts::end_edit(i64::from(client.session_id)),
                );
            }
        }
        if let Some(g) = guid {
            if live.vc_editing_scripts.remove(&g) {
                if let Some(vc) = live.version_control_service {
                    let _ = live.session.send_event(
                        vc,
                        "VersionControlService".into(),
                        "ScriptStopEdit".into(),
                        rustudio_net::scripts::version_control_stop_edit(&g),
                    );
                }
            }
        }
        if live.live_ot_sessions.is_empty() && live.vc_editing_scripts.is_empty() {
            Self::send_collab_status(live, 1);
        }
    }

    /// Broadcasts the local caret/selection to peers via `RemoteCursorService`
    /// (throttled in Live Scripting mode).
    pub fn live_script_cursor_moved(
        &mut self,
        reference: rbx_types::Ref,
        anchor_line: usize,
        anchor_col: usize,
        pos_line: usize,
        pos_col: usize,
    ) {
        if self.live_collab_editing_enabled() {
            return;
        }
        let Some(guid) = self.game.doc.dom.get_by_ref(reference).and_then(|i| {
            match i.properties.get(&rbx_dom_weak::ustr("ScriptGuid")) {
                Some(rbx_types::Variant::String(g)) if !g.is_empty() => Some(g.clone()),
                _ => None,
            }
        }) else {
            return;
        };
        let Some(live) = self
            .cloud
            .live
            .as_mut()
            .filter(|l| l.document_id == Some(self.game.doc.id))
        else {
            return;
        };
        let Some(rcs) = live.remote_cursor_service else {
            return;
        };
        let key = (anchor_line, anchor_col, pos_line, pos_col);
        if let Some((prev, at)) = live.last_remote_cursor_sent.get(&reference) {
            if *prev == key || at.elapsed() < std::time::Duration::from_millis(80) {
                return;
            }
        }
        let ts = live
            .live_ot_sessions
            .get(&reference)
            .map(|c| c.timestamps())
            .unwrap_or_default();
        let payload = rustudio_net::jupiter::encode_remote_cursor(
            &[rustudio_net::jupiter::CursorSpan {
                anchor_line,
                anchor_col,
                pos_line,
                pos_col,
            }],
            ts,
        );
        if live
            .session
            .send_event(
                rcs,
                "RemoteCursorService".into(),
                "UpdateClientRemoteCursorPosition".into(),
                rustudio_net::scripts::remote_cursor_update(&guid, payload),
            )
            .is_ok()
        {
            live.last_remote_cursor_sent
                .insert(reference, (key, std::time::Instant::now()));
        }
    }

    /// Server base source for a script in an active Team Create session (used
    /// for inline draft diff bars in the script editor gutter).
    pub fn live_script_base_source(&self, reference: rbx_types::Ref) -> Option<String> {
        let live = self.cloud.live.as_ref().filter(|l| l.document_id == Some(self.game.doc.id))?;
        let id = live.model.server_id(reference)?;
        live.drafts.source(id).map(str::to_string)
    }

    fn commit_live_draft(&mut self, server_id: u64, overwrite: bool) {
        let Some(live) = self
            .cloud
            .live
            .as_mut()
            .filter(|l| l.document_id == Some(self.game.doc.id))
        else {
            return;
        };
        let Some(reference) = live.model.reference(server_id) else {
            self.error("The script was removed on the server; use Restore in Drafts to recreate it.");
            return;
        };
        let result = live.drafts.commit_text(server_id, overwrite).and_then(|text| {
            let inst = self
                .game
                .doc
                .dom
                .get_by_ref(reference)
                .ok_or("The script was removed")?;
            let guid = inst
                .properties
                .get(&"ScriptGuid".into())
                .and_then(|v| {
                    if let rbx_types::Variant::String(g) = v {
                        Some(g.clone())
                    } else {
                        None
                    }
                });
            if let (Some(service), Some(guid)) = (live.script_service, guid) {
                Self::ensure_live_scripting_config_sent(live)?;
                let request = live.next_script_request;
                live.next_script_request = live
                    .next_script_request
                    .checked_add(1)
                    .ok_or("Script request counter exhausted")?;
                let base = live
                    .drafts
                    .source(server_id)
                    .ok_or("The server source is unavailable")?;
                let args = rustudio_net::scripts::replace(request, &guid, base, &text);
                live.session
                    .send_event(
                        service,
                        "LiveScriptingService".into(),
                        "SendAtomicOperation".into(),
                        args,
                    )
                    .map_err(|e| e.to_string())?;
                live.script_commits
                    .insert(request, (server_id, std::time::Instant::now(), text, false));
                Ok(true)
            } else {
                live.session
                    .send_property(
                        server_id,
                        inst.class.to_string(),
                        "Source".into(),
                        rustudio_net::replicator::PropValue::String(text),
                    )
                    .map_err(|e| e.to_string())?;
                live.drafts.submitted(server_id);
                Ok(false)
            }
        });
        match result {
            Ok(true) => self.info("Waiting for the server to confirm the script commit"),
            Ok(false) => self.info("Script draft sent; its recovery copy is retained"),
            Err(error) => self.error(error),
        }
    }

    pub fn live_draft_toolbar(&mut self,ui:&mut egui::Ui,reference:rbx_types::Ref) {
        let Some(live)=self.cloud.live.as_ref().filter(|l|l.document_id==Some(self.game.doc.id)) else {return;};
        let Some(id)=live.model.server_id(reference) else {return;};
        let Some(draft)=live.drafts.get(id).cloned() else {
            return;
        };
        let conflict=live.drafts.conflict(id);
        let committing=live.script_commits.values().any(|(script,_,_,_)| *script==id);
        let server=live.drafts.source(id).unwrap_or("").to_string();
        let mut action=0;
        egui::Frame::NONE
            .fill(theme::panel_dark())
            .stroke(egui::Stroke::new(1.0, if conflict { theme::warn() } else { theme::divider() }))
            .inner_margin(egui::Margin::symmetric(10, 5))
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    let dot_col = if conflict { theme::warn() } else { theme::accent() };
                    ui.label(egui::RichText::new("●").size(10.0).color(dot_col));
                    ui.label(
                        egui::RichText::new(if conflict {
                            "Draft conflicts with a newer server version"
                        } else if draft.submitted {
                            "Draft sent to server"
                        } else {
                            "Uncommitted draft"
                        })
                        .size(12.0)
                        .color(if conflict { theme::warn() } else { theme::text() }),
                    );
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui
                            .add_enabled(
                                !committing,
                                egui::Button::new(egui::RichText::new("Discard").size(11.5).color(theme::text_dim())),
                            )
                            .on_hover_text("Revert to the server version")
                            .clicked()
                        {
                            action = 2;
                        }
                        if !draft.submitted {
                            let label = if conflict { "Replace Server" } else { "Commit" };
                            if ui
                                .add_enabled(
                                    !committing,
                                    egui::Button::new(egui::RichText::new(label).size(11.5).color(egui::Color32::WHITE))
                                        .fill(theme::accent()),
                                )
                                .clicked()
                            {
                                action = 1;
                            }
                        }
                    });
                });
            });
        if conflict {
            egui::CollapsingHeader::new("Compare server and draft").show(ui, |ui| {
                crate::drafts_panel::draw_source_diff(
                    ui,
                    ("live_draft_diff", id),
                    "Server",
                    "My Draft",
                    &server,
                    &draft.text,
                    200.0,
                );
            });
        }
        if action == 1 {
            self.commit_live_draft(id, conflict);
        } else if action == 2 {
            self.discard_live_draft(reference);
        }
    }

    pub fn discard_live_draft(&mut self,reference:rbx_types::Ref) {
        let Some(live)=self.cloud.live.as_mut() else {return;};
        let Some(id)=live.model.server_id(reference) else {return;};
        self.discard_live_draft_by_id(id);
    }

    fn discard_live_draft_by_id(&mut self, server_id: u64) {
        let Some(live) = self.cloud.live.as_mut() else {
            return;
        };
        live.deleted_drafts.remove(&server_id);
        let reference = live.model.reference(server_id);
        if let Some(source) = live.drafts.discard(server_id) {
            if let Some(reference) = reference {
                if self.game.doc.dom.get_by_ref(reference).is_some() {
                    self.game.doc.set_props(
                        "Discard script draft",
                        vec![(reference, "Source".into(), rbx_types::Variant::String(source.clone()))],
                        None,
                    );
                    if let Some(buf) = self.scripts.bufs.get_mut(&reference) {
                        buf.text = source;
                    }
                }
            }
        }
    }

    /// Dockable native Drafts panel (`Tab::Drafts`, Window > Script > Drafts).
    pub fn drafts_panel_ui(&mut self, ui: &mut egui::Ui) {
        let collab_editing = self.live_collab_editing_enabled();
        let (live_active, entries) = if let Some(live) = self
            .cloud
            .live
            .as_ref()
            .filter(|l| l.document_id == Some(self.game.doc.id))
        {
            let mut list: Vec<crate::drafts_panel::DraftEntry> = Vec::new();
            let mut ids: Vec<u64> = live.drafts.ids().collect();
            ids.sort_unstable();
            for sid in ids {
                let Some(draft) = live.drafts.get(sid) else {
                    continue;
                };
                let server_source = live.drafts.source(sid).unwrap_or("").to_string();
                let script_ref = live
                    .model
                    .reference(sid)
                    .filter(|r| self.game.doc.dom.get_by_ref(*r).is_some());
                let (name, full_path, class_name, script_guid, deleted_on_server) =
                    if let Some(r) = script_ref {
                        let inst = self.game.doc.dom.get_by_ref(r).unwrap();
                        let guid = match inst.properties.get(&rbx_dom_weak::ustr("ScriptGuid")) {
                            Some(rbx_types::Variant::String(g)) => g.clone(),
                            _ => String::new(),
                        };
                        (
                            inst.name.clone(),
                            crate::live_sync::path(&self.game.doc, r),
                            inst.class.to_string(),
                            guid,
                            false,
                        )
                    } else if let Some((name, class, guid)) = live.deleted_drafts.get(&sid) {
                        (
                            name.clone(),
                            live.labels
                                .get(&sid)
                                .cloned()
                                .unwrap_or_else(|| name.clone()),
                            class.clone(),
                            guid.clone(),
                            true,
                        )
                    } else {
                        (
                            format!("Script #{sid}"),
                            format!("Deleted script #{sid}"),
                            "Script".to_string(),
                            String::new(),
                            true,
                        )
                    };
                let status = if deleted_on_server {
                    crate::drafts_panel::DraftEntryStatus::DeletedOnServer
                } else if live.drafts.conflict(sid) {
                    crate::drafts_panel::DraftEntryStatus::Conflict
                } else if draft.submitted {
                    crate::drafts_panel::DraftEntryStatus::Submitted
                } else {
                    crate::drafts_panel::DraftEntryStatus::Modified
                };
                let mut peer_editors = Vec::new();
                if !script_guid.is_empty() {
                    if let Some(uids) = live.vc_script_editors.get(&script_guid) {
                        for &uid in uids {
                            if Some(uid) == live.owner_user {
                                continue;
                            }
                            let label = live
                                .players
                                .iter()
                                .find(|(_, &u)| u == uid)
                                .and_then(|(&pid, _)| live.model.reference(pid))
                                .and_then(|r| self.game.doc.dom.get_by_ref(r))
                                .map(|p| p.name.clone())
                                .unwrap_or_else(|| format!("User {uid}"));
                            peer_editors.push(label);
                        }
                        peer_editors.sort();
                    }
                }
                list.push(crate::drafts_panel::DraftEntry {
                    script_ref,
                    server_id: sid,
                    script_guid,
                    name,
                    full_path,
                    class_name,
                    status,
                    base_source: draft.base.clone(),
                    draft_source: draft.text.clone(),
                    server_source,
                    peer_editors,
                });
            }
            list.sort_by(|a, b| a.full_path.cmp(&b.full_path));
            (true, list)
        } else {
            (false, Vec::new())
        };

        let actions = crate::drafts_panel::drafts_panel_ui(
            ui,
            &mut self.drafts_panel,
            &entries,
            live_active,
            collab_editing,
        );
        for action in actions {
            match action {
                crate::drafts_panel::DraftsAction::OpenScript(r) => {
                    self.open_script.push(r);
                }
                crate::drafts_panel::DraftsAction::Commit(ids) => {
                    for sid in ids {
                        self.commit_live_draft(sid, false);
                    }
                }
                crate::drafts_panel::DraftsAction::CommitReplacing(sid) => {
                    self.commit_live_draft(sid, true);
                }
                crate::drafts_panel::DraftsAction::Discard(ids) => {
                    for sid in ids {
                        self.discard_live_draft_by_id(sid);
                    }
                }
                crate::drafts_panel::DraftsAction::Restore(sid) => {
                    let restore_info = self.cloud.live.as_ref().and_then(|live| {
                        let draft = live.drafts.get(sid)?.text.clone();
                        let (name, class, _) = live
                            .deleted_drafts
                            .get(&sid)
                            .cloned()
                            .unwrap_or_else(|| ("RestoredScript".into(), "Script".into(), String::new()));
                        Some((name, class, draft))
                    });
                    if let Some((name, class, text)) = restore_info {
                        let target_service = match class.as_str() {
                            "LocalScript" => "StarterPlayer",
                            "ModuleScript" => "ReplicatedStorage",
                            _ => "ServerScriptService",
                        };
                        let parent = self
                            .game
                            .doc
                            .dom
                            .root()
                            .children()
                            .iter()
                            .copied()
                            .find(|&c| {
                                self.game
                                    .doc
                                    .dom
                                    .get_by_ref(c)
                                    .is_some_and(|i| i.class.as_str() == target_service)
                            })
                            .or_else(|| self.game.doc.workspace())
                            .unwrap_or_else(|| self.game.doc.dom.root_ref());
                        let new_ref = self.game.doc.insert(
                            parent,
                            rbx_dom_weak::InstanceBuilder::new(class)
                                .with_name(name.clone())
                                .with_property("Source", rbx_types::Variant::String(text)),
                        );
                        self.discard_live_draft_by_id(sid);
                        self.open_script.push(new_ref);
                        self.info(format!("Restored deleted draft \"{name}\" under {target_service}."));
                    }
                }
            }
        }
    }

    /// Sends one frame's journal marks, planned by [`crate::live_sync`].
    fn send_live_edits(&mut self, live: &mut LiveView, marks: &[rustudio_core::doc::Mark]) {
        use crate::live_sync::LiveOp;
        let collab_editing = self.live_collab_editing_enabled();
        crate::live_sync::renew_shared_script_guids(&mut self.game.doc, &live.model, marks);
        let session = &live.session;
        let plan = crate::live_sync::plan(&self.game.doc, &mut live.model, marks, &mut || session.allocate_id().map_err(|e| e.to_string()));
        for (reference, message) in plan.skipped {
            let path = crate::live_sync::path(&self.game.doc, reference);
            self.warn(format!("Team Create: not synchronized: {message}"));
            live.unsynced.push(UnsyncedEdit { reference: Some(reference), path: Some(path), message });
        }
        for (reference, message) in plan.unsynced {
            let path = crate::live_sync::path(&self.game.doc, reference);
            live.sync_failed = true;
            self.warn(format!("Team Create: not synchronized: {message}"));
            live.unsynced.push(UnsyncedEdit { reference: Some(reference), path: Some(path), message });
        }
        for op in plan.ops {
            let (reference, path, label, result) = match op {
                LiveOp::Create { reference, id, class, parent, props } => {
                    let path = crate::live_sync::path(&self.game.doc, reference);
                    let label = format!("created {path}");
                    if let Some((_, rustudio_net::replicator::PropValue::String(source))) = props.iter().find(|(n, _)| n == "Source") {
                        let guid = self.game.doc.prop(reference, "ScriptGuid").and_then(|v| if let rbx_types::Variant::String(g) = v { Some(g) } else { None });
                        if let Err(error) = live.drafts.register(id, guid.as_deref(), source.clone()) { self.warn(error); }
                    }
                    live.labels.insert(id, path.clone());
                    log::info!("Team Create: {label} ({class} {id:#x} under {parent:#x})");
                    (reference, path, label, live.session.send_create(id, class, parent, props))
                }
                LiveOp::Reparent { reference, id, parent } => {
                    let path = crate::live_sync::path(&self.game.doc, reference);
                    (reference, path.clone(), format!("moved {path}"), live.session.send_reparent(id, parent))
                }
                LiveOp::Property { reference, id, class, name, value } => {
                    let path = crate::live_sync::path(&self.game.doc, reference);
                    (reference, path.clone(), format!("set {path}.{name}"), live.session.send_property(id, class, name, value))
                }
                LiveOp::Source { id, text } => {
                    let reference = live.model.reference(id);
                    if collab_editing {
                        if let Err(error) = live.drafts.edit(id, text) {
                            self.warn(error);
                        } else if let Some(guid) = reference
                            .and_then(|r| self.game.doc.prop(r, "ScriptGuid"))
                            .and_then(|v| match v {
                                rbx_types::Variant::String(g) if !g.is_empty() => Some(g),
                                _ => None,
                            })
                        {
                            if live.vc_editing_scripts.insert(guid.clone()) {
                                if let Some(vc) = live.version_control_service {
                                    let _ = live.session.send_event(
                                        vc,
                                        "VersionControlService".into(),
                                        "ScriptStartEdit".into(),
                                        rustudio_net::scripts::version_control_start_edit(&guid),
                                    );
                                }
                            }
                        }
                        continue;
                    }
                    // Live Scripting mode (Roblox Studio default): sync edits straight to the server!
                    let mut synced_via_ot = false;
                    if let (Some(r), Some(service)) = (reference, live.script_service) {
                        if let Some(client) = live.live_ot_sessions.get_mut(&r) {
                            if client.opened {
                                if let Some(jupiter_op) = client.local_edit(&text) {
                                    let args = rustudio_net::scripts::send_operation(
                                        i64::from(client.session_id),
                                        jupiter_op.to_json(),
                                    );
                                    if let Err(error) = live.session.send_event(
                                        service,
                                        "LiveScriptingService".into(),
                                        "SendOperation".into(),
                                        args,
                                    ) {
                                        self.warn(format!("Live Scripting: failed to send edit: {error}"));
                                    } else {
                                        live.drafts.receive(id, text.clone());
                                        synced_via_ot = true;
                                    }
                                } else {
                                    synced_via_ot = true;
                                }
                            }
                        }
                    }
                    if !synced_via_ot {
                        let inst_meta = reference.and_then(|r| self.game.doc.dom.get_by_ref(r)).map(|i| {
                            let guid = match i.properties.get(&rbx_dom_weak::ustr("ScriptGuid")) {
                                Some(rbx_types::Variant::String(g)) if !g.is_empty() => Some(g.clone()),
                                _ => None,
                            };
                            (i.class.to_string(), guid)
                        });
                        if let (Some(service), Some((_, Some(guid))), Some(base)) = (
                            live.script_service,
                            inst_meta.as_ref(),
                            live.drafts.source(id).map(str::to_string),
                        ) {
                            if Self::ensure_live_scripting_config_sent(live).is_ok() {
                                let request = live.next_script_request;
                                live.next_script_request = live.next_script_request.saturating_add(1);
                                let args = rustudio_net::scripts::replace(request, guid, &base, &text);
                                match live.session.send_event(
                                    service,
                                    "LiveScriptingService".into(),
                                    "SendAtomicOperation".into(),
                                    args,
                                ) {
                                    Ok(()) => {
                                        live.script_commits.insert(
                                            request,
                                            (id, std::time::Instant::now(), text.clone(), true),
                                        );
                                        live.drafts.receive(id, text);
                                    }
                                    Err(error) => {
                                        self.warn(format!("Live Scripting: atomic update failed: {error}"));
                                    }
                                }
                            }
                        } else if let Some((class, _)) = inst_meta {
                            if let Err(error) = live.session.send_property(
                                id,
                                class,
                                "Source".into(),
                                rustudio_net::replicator::PropValue::String(text.clone()),
                            ) {
                                self.warn(format!("Live Scripting: source property update failed: {error}"));
                            } else {
                                live.drafts.receive(id, text);
                            }
                        }
                    }
                    continue;
                }
                LiveOp::Delete { reference, id } => {
                    let path = live.labels.get(&id).cloned().unwrap_or_else(|| crate::live_sync::path(&self.game.doc, reference));
                    let label = format!("deleted {path}");
                    log::info!("Team Create: {label} ({id:#x})");
                    live.deleted.insert(id, (reference, path.clone(), label.clone()));
                    // 0x01 DeleteInstanceItem is the client->server delete; 0x1b DestroyInstanceItem
                    // is server->client only (ClientReplicator::readItem) and causes the TC server
                    // to reset the stream with 0x104 ("Error while receiving data").
                    let res = live.session.send_delete(id);
                    (reference, path, label, res)
                }
            };
            match result {
                Ok(()) => live.sent.push_back((std::time::Instant::now(), label)),
                Err(error) => {
                    live.sync_failed = true;
                    self.warn(format!("Team Create: {label} was not sent: {error}"));
                    live.unsynced.push(UnsyncedEdit { reference: Some(reference), path: Some(path), message: label });
                }
            }
        }
        // Kept for the disconnect report only.
        while live.sent.front().is_some_and(|(at, _)| at.elapsed() > UNCONFIRMED_WINDOW) { live.sent.pop_front(); }
    }

    /// Instances the server sent under one referent: rustudio can't name
    /// either, so it won't edit or delete them (a delete by that referent
    /// could remove the other one).
    fn report_live_conflicts(&mut self, live: &mut LiveView) {
        for (id, first, second) in live.model.take_conflicts() {
            let (a, b) = (crate::live_sync::path(&self.game.doc, first), crate::live_sync::path(&self.game.doc, second));
            log::warn!("Team Create (place={}): referent {id:#x} is used by both {a} and {b}", live.place);
            self.error(format!("Team Create: the server holds two instances under one referent ({a} and {b}); rustudio will not edit or delete either. Change them in Roblox Studio"));
        }
    }

    /// After a disconnect: the edits that never left, and the ones sent just
    /// before it that the server may not have applied (it doesn't confirm
    /// edits; a reset drops whatever it had not processed).
    fn report_live_loss(&mut self, live: &LiveView) {
        let recent: Vec<&String> = live.sent.iter().filter(|(at, _)| at.elapsed() <= UNCONFIRMED_WINDOW).map(|(_, l)| l).collect();
        if live.unsynced.is_empty() && recent.is_empty() { return; }
        let list = |items: &[&String]| {
            let mut text = items.iter().take(12).map(|l| format!("\n  • {l}")).collect::<String>();
            if items.len() > 12 { text += &format!("\n  … and {} more (all in the log)", items.len() - 12); }
            text
        };
        let mut message = String::from("Team Create disconnected. Your local copy still has every edit; the server may not.");
        if !live.unsynced.is_empty() {
            let items: Vec<&String> = live.unsynced.iter().map(|u| &u.message).collect();
            message += &format!("\n{} local edit(s) never reached the server:{}", items.len(), list(&items));
        }
        if !recent.is_empty() {
            message += &format!("\n{} edit(s) sent in the last {} s before the disconnect may not have been applied:{}", recent.len(), UNCONFIRMED_WINDOW.as_secs(), list(&recent));
        }
        message += "\nKeep a local copy (File > Save As), then reopen the live place and compare.";
        for label in live.unsynced.iter().map(|u| &u.message).chain(recent.iter().copied()) { log::warn!("Team Create edit possibly not on the server (place={}): {label}", live.place); }
        self.error(message);
    }

    fn poll_live_team_create(&mut self, ctx: &egui::Context) {
        use rustudio_net::live::LiveEvent;
        let Some(mut live) = self.cloud.live.take() else { return; };
        let live_doc = live.document_id.unwrap_or(live.requested_document_id);
        if live_doc != self.game.doc.id {
            // Play shows its own document and keeps the live one aside: the
            // session stays (server changes wait in its bounded queue and
            // apply when Play stops). This returned without putting it back,
            // so the first frame of Play (an MCP play call included) dropped
            // the connection without a word, and every edit after it stayed
            // local while the window still looked live.
            if self.game.play_saved_doc().is_some_and(|d| d.id == live_doc) {
                self.cloud.live = Some(live);
                return;
            }
            // Another place replaced it: the session ends, and says so.
            log::info!("Team Create: left the live session of place {} (another place was opened)", live.place);
            self.warn(format!("Left the live Team Create session of place {}: another place was opened", live.place));
            self.note_live_ended(&live, "another place was opened");
            self.report_live_loss(&live);
            return;
        }
        if live.document_id.is_some() {
            match self.game.doc.marks_for(rustudio_core::doc::Reader::TeamCreate) {
                rustudio_core::doc::Marks::Some(marks) => self.send_live_edits(&mut live, &marks),
                // The journal overflowed: which edits were made is unknown.
                rustudio_core::doc::Marks::All => {
                    live.sync_failed = true;
                    live.unsynced.push(UnsyncedEdit {
                        reference: None,
                        path: None,
                        message: "a burst of edits too large for the change journal".into(),
                    });
                    self.error("Team Create: too many edits at once to synchronize; keep a local copy and reopen the live place");
                }
            }
        }
        if live.sync_failed {
            self.fail_live_save(&mut live, "Save blocked because some local edits have not synchronized; retain a local copy and reopen the live place");
        }
        if let Some(save) = live.save_pending.as_mut() {
            if save.sent.is_none() {
                if let Some(service) = live.publish_service {
                    use rustudio_net::replicator::PropValue as P;
                    let options=P::Dictionary(vec![("publish".into(),P::Bool(save.vt==VersionType::Published)),("upload_to_edge".into(),P::Bool(false))]);
                    match live.session.send_event(service,"TeamCreatePublishService".into(),"TeamCreatePlaceUploadRequest".into(),vec![options]) {
                        Ok(()) => save.sent=Some(std::time::Instant::now()),
                        Err(error) => self.fail_live_save(&mut live, error.to_string()),
                    }
                } else {
                    self.fail_live_save(&mut live, "The live server does not expose saving yet");
                }
            } else if save.sent.is_some_and(|at| at.elapsed() > std::time::Duration::from_secs(120)) {
                if save.attempts < MAX_LIVE_SAVE_ATTEMPTS {
                    save.attempts += 1;
                    save.sent = None;
                    let attempt = save.attempts;
                    self.info(format!(
                        "Team Create: still saving… (retrying {attempt}/{MAX_LIVE_SAVE_ATTEMPTS})"
                    ));
                } else {
                    self.fail_live_save(&mut live, "The Team Create server has not confirmed the save; check Version History before retrying");
                }
            }
        }
        let mut keep = true;
        let mut changed = false;
        // What the server's ops touched, so the scene, physics and effects
        // update only that instead of rebuilding everything (a full rebuild
        // per batch reset every particle and hitched ~twice a second, when a
        // collaborator's camera presence arrived).
        let mut live_marks: Vec<rustudio_core::doc::Mark> = Vec::new();
        let mut live_rebuild = false;
        let mut terrain_packets = Vec::new();
        let was_dirty = self.game.doc.dirty();
        // The saved terrain arrived (see `saved_terrain`): it goes in as the
        // server's own data, never sent back.
        if let Some(saved) = live.saved_terrain.as_ref().and_then(|rx| rx.try_recv().ok()) {
            live.saved_terrain = None;
            if live.document_id == Some(self.game.doc.id) {
                let mut loaded_voxels = false;
                let mut loaded_style = false;
                if let Some(ws) = self.game.doc.workspace() {
                    if let Some(terrain) = self.game.doc.find_child(ws, "Terrain") {
                        let need_voxels = live_terrain_without_voxels(&self.game.doc) == Some(terrain);
                        if let Some(inst) = self.game.doc.dom.get_by_ref_mut(terrain) {
                            if need_voxels {
                                if let Some(grid) = saved.smooth_grid {
                                    inst.properties.insert("SmoothGrid".into(), rbx_types::Variant::BinaryString(grid.into()));
                                    live_marks.push(rustudio_core::doc::Mark::Prop(terrain, "SmoothGrid".into()));
                                    loaded_voxels = true;
                                }
                            }
                            if !inst.properties.contains_key(&rbx_dom_weak::ustr("MaterialColors")) {
                                if let Some(colors) = saved.material_colors {
                                    inst.properties.insert("MaterialColors".into(), rbx_types::Variant::BinaryString(colors.into()));
                                    live_marks.push(rustudio_core::doc::Mark::Prop(terrain, "MaterialColors".into()));
                                    loaded_style = true;
                                }
                            }
                            if !inst.properties.contains_key(&rbx_dom_weak::ustr("GrassLength")) {
                                if let Some(gl) = saved.grass_length {
                                    inst.properties.insert("GrassLength".into(), rbx_types::Variant::Float32(gl));
                                    live_marks.push(rustudio_core::doc::Mark::Prop(terrain, "GrassLength".into()));
                                    loaded_style = true;
                                }
                            }
                            if !inst.properties.contains_key(&rbx_dom_weak::ustr("Decoration")) {
                                if let Some(dec) = saved.decoration {
                                    inst.properties.insert("Decoration".into(), rbx_types::Variant::Bool(dec));
                                    live_marks.push(rustudio_core::doc::Mark::Prop(terrain, "Decoration".into()));
                                    loaded_style = true;
                                }
                            }
                        }
                    }
                }
                if let Some(use_2022) = saved.use_2022_materials {
                    let root = self.game.doc.dom.root_ref();
                    if let Some(ms) = self.game.doc.find_child(root, "MaterialService") {
                        if let Some(inst) = self.game.doc.dom.get_by_ref_mut(ms) {
                            let has_2022 = inst.properties.contains_key(&rbx_dom_weak::ustr("Use2022Materials"))
                                || inst.properties.contains_key(&rbx_dom_weak::ustr("Use2022MaterialsXml"));
                            if !has_2022 {
                                inst.properties.insert("Use2022MaterialsXml".into(), rbx_types::Variant::Bool(use_2022));
                                live_marks.push(rustudio_core::doc::Mark::Prop(ms, "Use2022MaterialsXml".into()));
                                loaded_style = true;
                            }
                        }
                    }
                }
                if loaded_voxels || loaded_style {
                    changed = true;
                    if loaded_voxels {
                        self.info("Team Create: terrain loaded from the place's saved version");
                    }
                }
            }
        }
        // Limit UI work per frame while retaining the stream's batch ordering.
        let started = std::time::Instant::now();
        let budget = std::time::Duration::from_millis(if live.backlogged { 60 } else { 12 });
        live.backlogged = true;
        while started.elapsed() < budget {
            let event = match live.session.events.try_recv() {
                Ok(event) => event,
                Err(std::sync::mpsc::TryRecvError::Empty) => {
                    live.backlogged = false;
                    break;
                }
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    self.warn("Team Create connection ended"); self.note_live_ended(&live, "the connection ended"); self.report_live_loss(&live); keep = false; break;
                }
            };
            match event {
                LiveEvent::Stage(stage) => {
                    log::info!("Team Create join stage (place={}): {stage:?}", live.place);
                    if live.document_id.is_none() {
                        if let Some(j) = self.cloud.join.as_mut() { j.stage(stage); }
                    }
                }
                LiveEvent::Waiting(attempt, message) => {
                    if let Some(j) = self.cloud.join.as_mut() { j.waiting(attempt, message); }
                }
                LiveEvent::Batch(ops) => {
                    let joining = live.document_id.is_none();
                    if live.document_id.is_some() {
                        std::mem::swap(live.model.dom_mut(), &mut self.game.doc.dom);
                    }
                    for op in ops {
                        if let rustudio_net::replicator::RepOp::Terrain { id, chunks } = op {
                            terrain_packets.push((id, chunks));
                            continue;
                        }
                        if let rustudio_net::replicator::RepOp::NewInstance { id, .. } | rustudio_net::replicator::RepOp::ChangeProperty { id, .. } | rustudio_net::replicator::RepOp::ChangeAttribute { id, .. } | rustudio_net::replicator::RepOp::Reparent { id, .. } = &op {
                            if let Some((reference, path, label)) = live.deleted.remove(id) {
                                let message = format!("{label}: the server still has it (it sent a change to it after the delete); delete it again or in Roblox Studio");
                                log::warn!("Team Create (place={}): {message} ({id:#x})", live.place);
                                self.error(format!("Team Create: {message}"));
                                live.sync_failed = true;
                                live.unsynced.push(UnsyncedEdit { reference: Some(reference), path: Some(path), message });
                            }
                        }
                        if let rustudio_net::replicator::RepOp::Event {id,name,args} = &op {
                            if Some(*id)==live.script_service && name=="LiveScriptingService.SendAtomicUpdateResponse" {
                                use rustudio_net::replicator::PropValue as P;
                                if let [P::Int(request) | P::Int64(request), P::Enum(status)] = args.as_slice() {
                                    if let Some((script,_,text,is_live_auto))=live.script_commits.remove(request) {
                                        match (status, is_live_auto) {
                                            (0, true) => {
                                                live.drafts.confirmed(script, text);
                                            }
                                            (0, false) => {
                                                live.drafts.confirmed(script, text);
                                                self.info("Script draft committed by the Team Create server");
                                            }
                                            (2, true) => {
                                                self.warn("Live Scripting: script changed concurrently on the server");
                                            }
                                            (2, false) => {
                                                live.drafts.rejected(script);
                                                self.warn("The script changed on the server; your draft was retained for comparison");
                                            }
                                            (_, true) => {
                                                self.warn("Live Scripting: server rejected script update");
                                            }
                                            (_, false) => {
                                                self.error("The server rejected the script commit; your draft was retained");
                                            }
                                        }
                                    }
                                }
                            }
                            if Some(*id) == live.script_service && name == "LiveScriptingService.OpenedWithSource" {
                                use rustudio_net::replicator::PropValue as P;
                                if let [P::Int(sid) | P::Int64(sid), P::String(source)] = args.as_slice() {
                                    if let Some(&script_ref) = live.ot_by_session_id.get(&(*sid as i32)) {
                                        if let Some(client) = live.live_ot_sessions.get_mut(&script_ref) {
                                            client.on_opened(source.clone());
                                        }
                                        if let Some(server_id) = live.model.server_id(script_ref) {
                                            live.drafts.receive(server_id, source.clone());
                                        }
                                        if let Some(inst) = live.model.dom_mut().get_by_ref_mut(script_ref) {
                                            inst.properties.insert(
                                                rbx_dom_weak::ustr("Source"),
                                                rbx_types::Variant::String(source.clone()),
                                            );
                                        }
                                        if let Some(buf) = self.scripts.bufs.get_mut(&script_ref) {
                                            buf.text = source.clone();
                                        }
                                        live_marks.push(rustudio_core::doc::Mark::Prop(
                                            script_ref,
                                            rbx_dom_weak::ustr("Source"),
                                        ));
                                    }
                                }
                            }
                            if Some(*id) == live.script_service && name == "LiveScriptingService.SendOperation" {
                                use rustudio_net::replicator::PropValue as P;
                                if let [P::Int(sid) | P::Int64(sid), P::String(op_json)] = args.as_slice() {
                                    if let Ok(remote_op) = rustudio_net::jupiter::JupiterOp::from_json(op_json) {
                                        if let Some(&script_ref) = live.ot_by_session_id.get(&(*sid as i32)) {
                                            if let Some(client) = live.live_ot_sessions.get_mut(&script_ref) {
                                                let (new_text, transformed_atoms) = client.receive_remote(&remote_op);
                                                if let Some(server_id) = live.model.server_id(script_ref) {
                                                    live.drafts.receive(server_id, new_text.clone());
                                                }
                                                if let Some(inst) = live.model.dom_mut().get_by_ref_mut(script_ref) {
                                                    inst.properties.insert(
                                                        rbx_dom_weak::ustr("Source"),
                                                        rbx_types::Variant::String(new_text.clone()),
                                                    );
                                                }
                                                if let Some(buf) = self.scripts.bufs.get_mut(&script_ref) {
                                                    buf.text = new_text.clone();
                                                }
                                                // Shift the local TextEdit caret/selection around remote edits cleanly.
                                                let ed_id = egui::Id::new(("script_text", script_ref));
                                                if let Some(mut st) = egui::TextEdit::load_state(ctx, ed_id) {
                                                    if let Some(cr) = st.cursor.char_range() {
                                                        let max_ch = new_text.chars().count();
                                                        let p = rustudio_net::jupiter::transform_char_offset(
                                                            cr.primary.index.0,
                                                            &transformed_atoms,
                                                        )
                                                        .min(max_ch);
                                                        let s = rustudio_net::jupiter::transform_char_offset(
                                                            cr.secondary.index.0,
                                                            &transformed_atoms,
                                                        )
                                                        .min(max_ch);
                                                        st.cursor.set_char_range(Some(
                                                            egui::text::CCursorRange::two(
                                                                egui::text::CCursor::new(s),
                                                                egui::text::CCursor::new(p),
                                                            ),
                                                        ));
                                                        st.store(ctx, ed_id);
                                                    }
                                                }
                                                live_marks.push(rustudio_core::doc::Mark::Prop(
                                                    script_ref,
                                                    rbx_dom_weak::ustr("Source"),
                                                ));
                                            }
                                        }
                                    }
                                }
                            }
                            if Some(*id) == live.script_service
                                && (name == "LiveScriptingService.KickFromEdit"
                                    || name == "LiveScriptingService.FailedToOpen")
                            {
                                use rustudio_net::replicator::PropValue as P;
                                if let Some(P::Int(sid) | P::Int64(sid)) = args.first() {
                                    if let Some(script_ref) = live.ot_by_session_id.remove(&(*sid as i32)) {
                                        live.live_ot_sessions.remove(&script_ref);
                                        live.remote_cursors.remove(&script_ref);
                                    }
                                }
                                if let Some(P::String(msg)) = args.get(1) {
                                    if !msg.is_empty() {
                                        self.warn(format!("Live Scripting: {msg}"));
                                    }
                                }
                            }
                            if Some(*id) == live.script_service && name == "LiveScriptingService.BroadcastMessage" {
                                use rustudio_net::replicator::PropValue as P;
                                if let Some(P::String(msg)) = args.first() {
                                    match args.get(1) {
                                        Some(P::Enum(1)) => self.warn(format!("Team Create: {msg}")),
                                        Some(P::Enum(2)) => self.error(format!("Team Create: {msg}")),
                                        _ => self.info(format!("Team Create: {msg}")),
                                    }
                                }
                            }
                            if Some(*id) == live.remote_cursor_service
                                && (name == "RemoteCursorService.BroadcastRemoteCursorPositions"
                                    || name == "RemoteCursorService.BroadcastRemoteCursorPositionsWithConnectionId")
                            {
                                use rustudio_net::replicator::PropValue as P;
                                let (target_ref, json_opt): (Option<rbx_types::Ref>, Option<&str>) = match args.as_slice() {
                                    [P::String(guid), P::String(json)] => {
                                        let r = live
                                            .live_ot_sessions
                                            .iter()
                                            .find(|(_, c)| c.script_guid == *guid)
                                            .map(|(&r, _)| r)
                                            .or_else(|| {
                                                live.model.dom_mut().descendants().find_map(|i| {
                                                    matches!(
                                                        i.properties.get(&rbx_dom_weak::ustr("ScriptGuid")),
                                                        Some(rbx_types::Variant::String(g)) if g == guid
                                                    )
                                                    .then_some(i.referent())
                                                })
                                            });
                                        (r, Some(json.as_str()))
                                    }
                                    [P::Int(cid) | P::Int64(cid), P::String(json)] => {
                                        (live.ot_by_session_id.get(&(*cid as i32)).copied(), Some(json.as_str()))
                                    }
                                    [P::Ref(Some(script_sid)), P::String(json)] => {
                                        (live.model.reference(*script_sid), Some(json.as_str()))
                                    }
                                    _ => (None, None),
                                };
                                if let (Some(script_ref), Some(json)) = (target_ref, json_opt) {
                                    let incoming = rustudio_net::jupiter::decode_remote_cursors(json);
                                    log::debug!(
                                        "Team Create remote cursors ({name}): {} peer(s) for {script_ref:?}",
                                        incoming.len()
                                    );
                                    let slot = live.remote_cursors.entry(script_ref).or_default();
                                    for uc in incoming {
                                        slot.retain(|existing| existing.owner_user_id != uc.owner_user_id);
                                        if !uc.cursors.is_empty() {
                                            slot.push(uc);
                                        }
                                    }
                                }
                            }
                            if Some(*id) == live.version_control_service
                                && (name == "VersionControlService.ScriptEditorAdded"
                                    || name == "VersionControlService.ScriptEditorRemoved")
                            {
                                use rustudio_net::replicator::PropValue as P;
                                if let Some(P::String(guid)) = args.first() {
                                    let editor_uid = match args.get(1) {
                                        Some(P::Int(u) | P::Int64(u)) if *u > 0 => Some(*u as u64),
                                        Some(P::Ref(Some(pid))) => live.players.get(pid).copied(),
                                        _ => None,
                                    };
                                    if let Some(uid) = editor_uid {
                                        if name.ends_with("Added") {
                                            live.vc_script_editors
                                                .entry(guid.clone())
                                                .or_default()
                                                .insert(uid);
                                        } else if let Some(set) = live.vc_script_editors.get_mut(guid) {
                                            set.remove(&uid);
                                        }
                                    }
                                }
                            }

                            if name=="Player.CloudEditSelectionChanged" {
                                if let Some(rustudio_net::replicator::PropValue::Array(values))=args.first() {
                                    live.selections.insert(*id,values.iter().filter_map(|v| if let rustudio_net::replicator::PropValue::Ref(Some(id))=v {Some(*id)} else {None}).take(512).collect());
                                }
                            }
                            if Some(*id)==live.publish_service && name=="TeamCreatePublishService.TeamCreatePlaceUploadResponse" {
                                use rustudio_net::replicator::PropValue as P;
                                if !matches!(args.first(), Some(P::Bool(true))) {
                                    self.fail_live_save(&mut live, "The Team Create server could not save the place");
                                } else if let Some(save) = live.save_pending.take() {
                                    let version = match args.get(1) {
                                        Some(P::Dictionary(metadata)) => metadata.iter().find_map(|(key, value)| match (key.as_str(), value) {
                                            ("version_number", P::Int(v) | P::Int64(v)) if *v > 0 => Some(*v as u64),
                                            _ => None,
                                        }),
                                        _ => None,
                                    };
                                    if let Some(version) = version {
                                        if let Some(origin) = self.game.doc.cloud.as_mut() {
                                            origin.version = version;
                                        }
                                        self.cloud.last_saved = Some((version, save.vt));
                                    }
                                    self.game.doc.mark_saved_at(save.revision);
                                    let place_name = live.origin.as_ref().map(|o| o.name.as_str())
                                        .or_else(|| self.game.doc.cloud.as_ref().map(|o| o.name.as_str()))
                                        .filter(|s| !s.is_empty())
                                        .unwrap_or_else(|| {
                                            let t = self.game.doc.title.strip_suffix(" (Live)").unwrap_or(&self.game.doc.title);
                                            if t.is_empty() { "Place" } else { t }
                                        })
                                        .to_string();
                                    self.system(format_cloud_save_message(save.vt, &place_name, "", false, None));
                                    if save.vt == VersionType::Published {
                                        if let (Some(universe_id), Some(av)) = (
                                            live.origin
                                                .as_ref()
                                                .map(|o| o.universe_id)
                                                .or_else(|| self.game.doc.cloud.as_ref().map(|o| o.universe_id)),
                                            self.game.doc.explicit_avatar_type(),
                                        ) {
                                            let client = self.game.account.shared_client();
                                            self.cloud.spawn(self.cloud.factory(client), move |api, tx| {
                                                if let Some(mut api) = api {
                                                    api.session = api.session.with_timeout(std::time::Duration::from_secs(20));
                                                    if let Err(err) = api.set_universe_avatar_type(universe_id, av) {
                                                        let _ = tx.send(Msg::Log(
                                                            Level::Warn,
                                                            format!("Place published, but could not update experience Avatar Type: {err}"),
                                                        ));
                                                    }
                                                }
                                            });
                                        }
                                    }
                                    if save.from_dialog && self.cloud_upload_mode().is_some() {
                                        self.cloud.upload_result = Some(Ok(version));
                                    }
                                }
                            }
                            if Some(*id)==live.publish_service && name=="TeamCreatePublishService.TeamCreateErrorStatus" {
                                use rustudio_net::replicator::PropValue as P;
                                match args.first() {
                                    Some(P::Enum(1))=>self.warn("The Team Create place is approaching the save size limit"),
                                    Some(P::Enum(0 | 2)) => self.fail_live_save(&mut live, "The Team Create server reported a save error"),
                                    _=>{},
                                }
                            }
                        }
                        if let rustudio_net::replicator::RepOp::ChangeProperty { id, name, value } = &op {
                            if name == "UserId" {
                                if let rustudio_net::replicator::PropValue::Int(u)
                                | rustudio_net::replicator::PropValue::Int64(u) = value
                                {
                                    let is_player = live
                                        .model
                                        .reference(*id)
                                        .and_then(|r| live.model.dom_mut().get_by_ref(r))
                                        .is_some_and(|i| i.class.as_str() == "Player");
                                    if is_player {
                                        let user = *u as u64;
                                        live.players.insert(*id, user);
                                        if Some(user) == live.owner_user
                                            && live.own_player.is_none_or(|prev| *id > prev)
                                        {
                                            live.own_player = Some(*id);
                                        }
                                    }
                                }
                            }
                        }
                        if let rustudio_net::replicator::RepOp::NewInstance { id, class, props, .. } = &op {
                            if class == "Player" {
                                if let Some(user) = props.iter().find_map(|(k, v)| {
                                    if k == "UserId" {
                                        match v {
                                            rustudio_net::replicator::PropValue::Int(user)
                                            | rustudio_net::replicator::PropValue::Int64(user) => {
                                                Some(*user as u64)
                                            }
                                            _ => None,
                                        }
                                    } else {
                                        None
                                    }
                                }) {
                                    live.players.insert(*id, user);
                                    if Some(user) == live.owner_user
                                        && live.own_player.is_none_or(|prev| *id > prev)
                                    {
                                        live.own_player = Some(*id);
                                    }
                                }
                            }
                        }
                        let source_id=match &op {
                            rustudio_net::replicator::RepOp::NewInstance {id,props,..} => {
                                let source=props.iter().find_map(|(k,v)| (k=="Source").then(|| live_source_text(v)).flatten());
                                if let Some(source)=source {
                                    let guid=props.iter().find_map(|(k,v)| if k=="ScriptGuid" {if let rustudio_net::replicator::PropValue::String(g)=v {Some(g.as_str())} else {None}} else {None});
                                    if let Err(error)=live.drafts.register(*id,guid,source) {self.warn(error);}
                                    Some(*id)
                                } else {None}
                            }
                            rustudio_net::replicator::RepOp::ChangeProperty {id,name,value} if name=="Source" => {
                                let ot_active = live
                                    .model
                                    .reference(*id)
                                    .and_then(|r| live.live_ot_sessions.get(&r))
                                    .is_some_and(|c| c.opened);
                                let auto_commit_in_flight = live
                                    .script_commits
                                    .values()
                                    .any(|(sid, _, _, _)| *sid == *id);
                                if !ot_active && !auto_commit_in_flight {
                                    if let Some(source)=live_source_text(value) {live.drafts.receive(*id,source);}
                                }
                                Some(*id)
                            }
                            _=>None,
                        };
                        let collaborator = match &op { rustudio_net::replicator::RepOp::NewInstance {id, class, ..} if class=="Collaborator" => Some(*id), _ => None };
                        use rustudio_net::replicator::RepOp as Op;
                        let touched = match &op {
                            Op::NewInstance { id, .. } | Op::Reparent { id, .. } => Some((*id, None)),
                            Op::ChangeProperty { id, name, .. } => Some((*id, Some(name.clone()))),
                            Op::ChangeAttribute { id, .. } => Some((*id, Some("Attributes".to_string()))),
                            Op::DeleteInstance { id } => {
                                if live.drafts.get(*id).is_some() {
                                    if let Some(inst) = live
                                        .model
                                        .reference(*id)
                                        .and_then(|r| live.model.dom_mut().get_by_ref(r))
                                    {
                                        let guid = match inst.properties.get(&rbx_dom_weak::ustr("ScriptGuid")) {
                                            Some(rbx_types::Variant::String(g)) => g.clone(),
                                            _ => String::new(),
                                        };
                                        live.deleted_drafts.insert(
                                            *id,
                                            (inst.name.clone(), inst.class.to_string(), guid),
                                        );
                                    }
                                }
                                live_rebuild = true;
                                None
                            }
                            Op::JoinDataBegin => { live_rebuild = true; None }
                            // A listed service may be made here, with children parked for it.
                            Op::Services(_) => { live_rebuild = true; None }
                            Op::Presence { .. } | Op::Event { .. } | Op::Unhandled { .. } | Op::NetAsset { .. } | Op::Terrain { .. } => None,
                        };
                        live.model.apply(op);
                        // Unions whose geometry just arrived on the 0xa5 channel.
                        for r in live.model.take_resolved() {
                            live_marks.push(rustudio_core::doc::Mark::Prop(r, rbx_dom_weak::ustr("SolidMeshHolder")));
                        }
                        // References sent before the instances they name, filled in now.
                        for (r, name) in live.model.take_resolved_refs() {
                            live_marks.push(rustudio_core::doc::Mark::Prop(r, name));
                        }
                        // The time of day as the server sends it (2026-11-05: rustudio
                        // joined Place B at ~02:xx while the place saves 14:00).
                        if let Some((id, Some(prop))) = &touched {
                            if prop == "TimeOfDay" || prop == "ClockTime" {
                                if let Some(inst) = live.model.reference(*id).and_then(|r| live.model.dom_mut().get_by_ref(r)) {
                                    let value = inst.properties.get(&rbx_dom_weak::ustr(prop)).map(|v| format!("{v:?}")).unwrap_or_default();
                                    let line = format!("Team Create: {} {:?}.{prop} = {value}", inst.class, inst.name);
                                    self.info(line);
                                }
                            }
                        }
                        if let Some((id, prop)) = touched {
                            match live.model.reference(id).filter(|r| live.model.dom_mut().get_by_ref(*r).is_some()) {
                                Some(r) => live_marks.push(match prop {
                                    Some(name) => rustudio_core::doc::Mark::Prop(r, rbx_dom_weak::ustr(&name)),
                                    None => rustudio_core::doc::Mark::Tree(r),
                                }),
                                // A NewInstance parked until its parent arrives
                                // touches nothing yet; a pending drain later
                                // shows up as its parent's own NewInstance.
                                None => {}
                            }
                        }
                        if let Some(id)=source_id {
                            if let Some(reference)=live.model.reference(id) {
                                // Never let a stale replicated `ChangeProperty("Source")`
                                // echo roll back an uncommitted draft, an active Jupiter OT
                                // live-scripting session, or an in-flight atomic update.
                                let keep_text = if let Some(draft)=live.drafts.get(id).filter(|d| !d.submitted) {
                                    Some(draft.text.clone())
                                } else if let Some(client)=live.live_ot_sessions.get(&reference).filter(|c| c.opened) {
                                    Some(client.text.clone())
                                } else {
                                    live.script_commits
                                        .iter()
                                        .filter(|(_, (sid, _, _, _))| *sid == id)
                                        .max_by_key(|(req, _)| *req)
                                        .map(|(_, (_, _, text, _))| text.clone())
                                };
                                if let Some(text) = keep_text {
                                    if let Some(inst)=live.model.dom_mut().get_by_ref_mut(reference) {inst.properties.insert("Source".into(),rbx_types::Variant::String(text));}
                                }
                            }
                        }
                        if let Some(reference) = collaborator.and_then(|id| live.model.reference(id)) { live.collaborators.insert(reference); }
                    }
                    if live.document_id.is_some() {
                        std::mem::swap(live.model.dom_mut(), &mut self.game.doc.dom);
                        changed = true;
                    }
                    if joining {
                        let n = live.model.instance_count();
                        if let Some(j) = self.cloud.join.as_mut() { j.data(n); }
                    }
                }
                LiveEvent::Ready => {
                    self.cloud.join = None;
                    if live.document_id.is_none() {
                        let dom = std::mem::replace(live.model.dom_mut(), rbx_dom_weak::WeakDom::new(
                            rbx_dom_weak::InstanceBuilder::new("DataModel")));
                        let title = live.origin.as_ref().map(|o| o.name.clone())
                            .unwrap_or_else(|| format!("Place {}", live.place));
                        let mut document = Document::from_play_dom(dom, format!("{title} (Live)"));
                        let origin = live.origin.clone().unwrap_or_else(|| CloudOrigin {
                            universe_id: live.universe,
                            place_id: live.place,
                            name: title.clone(),
                            experience: title.clone(),
                            team_create: Some(true),
                            ..CloudOrigin::default()
                        });
                        if let Some(root_inst) = document.dom.get_by_ref_mut(document.dom.root_ref()) {
                            let place_k = rbx_dom_weak::ustr("PlaceId");
                            if !root_inst.properties.contains_key(&place_k) {
                                root_inst
                                    .properties
                                    .insert(place_k, rbx_types::Variant::Int64(live.place as i64));
                            }
                            let game_k = rbx_dom_weak::ustr("GameId");
                            if !root_inst.properties.contains_key(&game_k) {
                                root_inst
                                    .properties
                                    .insert(game_k, rbx_types::Variant::Int64(live.universe as i64));
                            }
                        }
                        document.cloud = Some(origin);
                        document.ensure_current_camera(); // Studio's own, never sent (live_sync::local_camera)
                        self.set_document(document);
                        // A test run's --camera holds for the live document too.
                        if let Some([x, y, z, yaw, pitch]) = self.harness.run.camera {
                            self.game.cam.pos = glam::Vec3::new(x, y, z);
                            self.game.cam.yaw = yaw.to_radians();
                            self.game.cam.pitch = pitch.to_radians();
                            self.game.cam.focus = self.game.cam.pos + self.game.cam.forward() * 50.0;
                        }
                        live.document_id = Some(self.game.doc.id);
                        self.game.doc.marks_for(rustudio_core::doc::Reader::TeamCreate);
                        Self::sync_live_peers_from_dom(&self.game.doc.dom, &mut live);
                        live.publish_service = self.game.doc.dom.descendants().find(|i| i.class.as_str()=="TeamCreatePublishService").and_then(|i| live.model.server_id(i.referent()));
                        live.script_service=self.game.doc.dom.descendants().find(|i|i.class.as_str()=="LiveScriptingService").and_then(|i|live.model.server_id(i.referent()));
                        live.version_control_service = self.game.doc.dom.descendants().find(|i| i.class.as_str() == "VersionControlService").and_then(|i| live.model.server_id(i.referent()));
                        live.remote_cursor_service = self.game.doc.dom.descendants().find(|i| i.class.as_str() == "RemoteCursorService").and_then(|i| live.model.server_id(i.referent()));
                        live.collaborators_service = self.game.doc.dom.descendants().find(|i| i.class.as_str() == "CollaboratorsService").and_then(|i| live.model.server_id(i.referent()));
                        if let Some(vc) = live.version_control_service {
                            let _ = live.session.send_event(
                                vc,
                                "VersionControlService".into(),
                                "RequestAllEditorsSignal".into(),
                                rustudio_net::scripts::version_control_request_editors(),
                            );
                        }
                        Self::send_collab_status(&mut live, 1);
                        self.cloud.open = false;
                        self.info(format!("Joined live Team Create place {}: {} instances", live.place, live.model.instance_count()));
                        if (live.terrain_lods.is_empty() && terrain_packets.is_empty()
                            && live_terrain_without_voxels(&self.game.doc).is_some())
                            || live_missing_terrain_style(&self.game.doc)
                        {
                            live.saved_terrain = self.game.account.shared_client().and_then(|client| saved_terrain(client, live.place));
                        }
                        self.report_live_conflicts(&mut live);
                    }
                }
                LiveEvent::Identity(user) => {
                    live.owner_user = Some(user);
                    if live.last_collab_status.is_none() && live.collaborators_service.is_some() {
                        Self::send_collab_status(&mut live, 1);
                    }
                }
                LiveEvent::EditRejected(message) => {
                    live.sync_failed = true;
                    self.fail_live_save(&mut live, "The Team Create server rejected a local edit during the save");
                    self.error(format!("Team Create: {message}"));
                }
                LiveEvent::EditFailed { id, error } => {
                    live.sync_failed = true;
                    let reference = live.model.reference(id);
                    let path = live.labels.get(&id).cloned()
                        .or_else(|| reference.map(|r| crate::live_sync::path(&self.game.doc, r)));
                    let what = path.clone().unwrap_or_else(|| format!("instance {id:#x}"));
                    self.error(format!("Team Create: {what} did not reach the server: {error}"));
                    live.unsynced.push(UnsyncedEdit { reference, path, message: format!("{what}: {error}") });
                }
                LiveEvent::PropertySkipped { id, name, reason } => {
                    let reference = live.model.reference(id);
                    let path = live.labels.get(&id).cloned()
                        .or_else(|| reference.map(|r| crate::live_sync::path(&self.game.doc, r)));
                    let what = path.clone().unwrap_or_else(|| format!("instance {id:#x}"));
                    self.warn(format!("Team Create: {what} was created without {name}: {reason}"));
                    live.unsynced.push(UnsyncedEdit { reference, path, message: format!("{what}.{name}: {reason}") });
                }
                LiveEvent::Notice(message) => self.warn(format!("Team Create: {message}")),
                LiveEvent::Error(e) => {
                    if live.document_id.is_none() { if let Some(j) = self.cloud.join.as_mut() { j.fail(e.clone()); } }
                    self.error(format!("Team Create: {e}")); self.note_live_ended(&live, &e); self.cloud.open_error = Some(e); self.report_live_loss(&live); keep = false; break;
                }
                LiveEvent::Disconnected(e) => {
                    if live.document_id.is_none() {
                        if let Some(j) = self.cloud.join.as_mut() { j.fail(e.clone()); }
                    } else if live.document_id == Some(self.game.doc.id) && self.cloud.live_reconnect.is_none() {
                        let delay = reconnect_backoff_secs(0);
                        self.cloud.live_reconnect = Some(LiveReconnect {
                            universe: live.universe,
                            place: live.place,
                            doc_id: self.game.doc.id,
                            attempt: 1,
                            next_at: std::time::Instant::now() + std::time::Duration::from_secs(delay),
                            ask_dirty_choice: false,
                        });
                    }
                    let reason = disconnect_reason(&e);
                    self.warn(format!("Team Create disconnected: {reason}"));
                    self.note_live_ended(&live, &reason);
                    self.report_live_loss(&live); keep = false; break;
                }
            }
        }
        if !terrain_packets.is_empty() {
            let mut packets = terrain_packets.into_iter();
            if let Some((id, first)) = packets.next() {
                let reference = live.model.reference(id);
                let dom = if live.document_id.is_some() {
                    &mut self.game.doc.dom
                } else {
                    live.model.dom_mut()
                };
                if let Some(inst) = reference.and_then(|r| dom.get_by_ref_mut(r))
                    .filter(|i| i.class.as_str() == "Terrain")
                {
                    let chunks = first.into_iter().chain(
                        packets.filter(|(target, _)| *target == id).flat_map(|(_, chunks)| chunks),
                    );
                    let first_live_packet = live.terrain_lods.is_empty();
                    let applied = write_live_terrain(inst, &mut live.terrain_lods, chunks);
                    if applied != 0 {
                        if first_live_packet {
                            log::info!("Team Create terrain source is the live chunk stream (place={})", live.place);
                        }
                        log::debug!("Team Create applied {applied} terrain chunks (place={})", live.place);
                        live.saved_terrain = None;
                        if let Some(r) = reference.filter(|_| live.document_id.is_some()) {
                            live_marks.push(rustudio_core::doc::Mark::Prop(r, "SmoothGrid".into()));
                            changed = true;
                        }
                    }
                }
            }
        }
        if changed {
            Self::sync_live_peers_from_dom(&self.game.doc.dom, &mut live);
            if live.document_id.is_some() { self.report_live_conflicts(&mut live); }
            if live_rebuild || live_marks.len() > rustudio_core::mech::JOURNAL_READER_LAG / 2 {
                self.game.doc.mark_all();
            } else {
                for m in live_marks {
                    match m {
                        rustudio_core::doc::Mark::Prop(r, name) => self.game.doc.mark_prop(r, name),
                        rustudio_core::doc::Mark::Tree(r) => self.game.doc.mark_tree(r),
                    }
                }
            }
            self.game.doc.marks_for(rustudio_core::doc::Reader::TeamCreate); // Do not echo server changes.
            if !was_dirty { self.game.doc.mark_saved_at(self.game.doc.revision); }
        }
        if ctx.input(|i| !i.raw.events.is_empty()) {live.last_activity=std::time::Instant::now();}
        if live.document_id.is_some() && live.last_presence.elapsed() >= std::time::Duration::from_millis(200) {
            let camera = [self.game.cam.pos.x, self.game.cam.pos.y, self.game.cam.pos.z, self.game.cam.yaw, self.game.cam.pitch];
            if live.last_camera != Some(camera) {
                if let Some(id) = live.own_player {
                    let right = self.game.cam.right(); let up = self.game.cam.up(); let back = -self.game.cam.forward();
                    let value = rustudio_net::replicator::PropValue::CFrame { pos: self.game.cam.pos.to_array(),
                        rot: [right.x, up.x, back.x, right.y, up.y, back.y, right.z, up.z, back.z] };
                    if live.session.send_property(id, "Player".into(), "CloudEditCameraCoordinateFrame".into(), value).is_ok() { live.last_camera = Some(camera); }
                }
            }
            if let Some(player)=live.own_player {
                if live.last_selection.as_ref()!=Some(&self.game.doc.selection) {
                    let refs=self.game.doc.selection.iter().filter_map(|r|live.model.server_id(*r)).take(512).map(|id|rustudio_net::replicator::PropValue::Ref(Some(id))).collect();
                    if live.session.send_event(player,"Player".into(),"CloudEditSelectionChanged".into(),vec![rustudio_net::replicator::PropValue::Array(refs)]).is_ok() {live.last_selection=Some(self.game.doc.selection.clone());}
                }
                let active=live.last_activity.elapsed()<std::time::Duration::from_secs(300);
                if live.last_active!=Some(active) && live.session.send_property(player,"Player".into(),"CloudEditPlayerActive".into(),rustudio_net::replicator::PropValue::Bool(active)).is_ok() {live.last_active=Some(active);}
            }
            live.last_presence = std::time::Instant::now();
        }
        if live.document_id.is_some() {
            self.collect_live_collaborators(&live);
        }
        let timed_out: Vec<(i64, bool)> = live
            .script_commits
            .iter()
            .filter_map(|(request, (_, sent, _, is_live_auto))| {
                (sent.elapsed() > std::time::Duration::from_secs(60)).then_some((*request, *is_live_auto))
            })
            .collect();
        for (request, is_live_auto) in timed_out {
            live.script_commits.remove(&request);
            if !is_live_auto {
                self.warn("The server has not confirmed the script commit; the local draft is retained");
            }
        }
        if let Err(error)=live.drafts.flush_due() {self.warn(error);}
        if keep {
            self.cloud.live = Some(live);
            ctx.request_repaint_after(std::time::Duration::from_millis(16));
        } else {
            self.fail_live_save(&mut live, "Team Create disconnected before confirming the save; check Version History before retrying");
        }
    }

    /// Rebuild `live.collaborators`, `live.players`, and `live.own_player` strictly
    /// from live children of `CollaboratorsService` and `Players` (ignoring any dead
    /// instances destroyed or reparented to root on disconnect).
    fn sync_live_peers_from_dom(dom: &rbx_dom_weak::WeakDom, live: &mut LiveView) {
        let prev_own = live.own_player;
        live.collaborators.clear();
        live.players.clear();
        live.own_player = None;
        for &top in dom.root().children() {
            let Some(svc) = dom.get_by_ref(top) else { continue; };
            match svc.class.as_str() {
                "CollaboratorsService" => {
                    for &c in svc.children() {
                        if dom.get_by_ref(c).is_some_and(|i| i.class.as_str() == "Collaborator") {
                            live.collaborators.insert(c);
                        }
                    }
                }
                "Players" => {
                    for &p in svc.children() {
                        let Some(inst) = dom.get_by_ref(p) else { continue; };
                        if inst.class.as_str() != "Player" {
                            continue;
                        }
                        if let (Some(sid), Some(user)) = (
                            live.model.server_id(p),
                            inst.properties.get(&"UserId".into()).and_then(|v| match v {
                                rbx_types::Variant::Int64(id) if *id > 0 => Some(*id as u64),
                                rbx_types::Variant::Int32(id) if *id > 0 => Some(*id as u64),
                                _ => None,
                            }),
                        ) {
                            live.players.insert(sid, user);
                            if Some(user) == live.owner_user
                                && live.own_player.is_none_or(|prev| sid > prev)
                            {
                                live.own_player = Some(sid);
                            }
                        }
                    }
                }
                _ => {}
            }
        }
        live.selections.retain(|pid, _| live.players.contains_key(pid));
        if live.own_player != prev_own {
            live.last_camera = None;
            live.last_selection = None;
            live.last_active = None;
        }
    }

    fn live_player_for<'a>(
        dom: &'a rbx_dom_weak::WeakDom,
        live: &LiveView,
        uid: Option<u64>,
        name: &str,
    ) -> Option<(u64, &'a rbx_dom_weak::Instance)> {
        let mut best: Option<((u8, u64), u64, &'a rbx_dom_weak::Instance)> = None;
        for (&pid, &puid) in &live.players {
            let Some(p) = live.model.reference(pid).and_then(|r| dom.get_by_ref(r)) else {
                continue;
            };
            let matched = match uid {
                Some(u) if u > 0 => puid == u,
                _ => !name.is_empty() && p.name.eq_ignore_ascii_case(name),
            };
            if !matched {
                continue;
            }
            let has_cam = matches!(
                p.properties.get(&"CloudEditCameraCoordinateFrame".into()),
                Some(rbx_types::Variant::CFrame(_))
            );
            let has_sel = live.selections.get(&pid).is_some_and(|s| !s.is_empty());
            let score = (u8::from(has_cam) * 2) + u8::from(has_sel);
            let key = (score, pid);
            if best.is_none_or(|(bkey, _, _)| key > bkey) {
                best = Some((key, pid, p));
            }
        }
        best.map(|(_, pid, p)| (pid, p))
    }

    fn collect_live_collaborators(&mut self, live: &LiveView) {
        let mut entries: Vec<(f32, rustudio_core::math::Xform, [f32; 3], String)> = Vec::new();
        let mut seen_users: std::collections::HashSet<u64> = std::collections::HashSet::new();
        let mut seen_players: std::collections::HashSet<u64> = std::collections::HashSet::new();
        let push_selection_highlight =
            |doc: &Document,
             scene: &rustudio_render::scene::Scene,
             extra_highlights: &mut Vec<rustudio_render::highlight::HighlightDraw>,
             selection: &[u64],
             color: [f32; 3]| {
                let mut items = Vec::new();
                for id in selection {
                    let Some(sel_ref) = live
                        .model
                        .reference(*id)
                        .filter(|r| doc.dom.get_by_ref(*r).is_some())
                    else {
                        continue;
                    };
                    if scene.get(sel_ref).is_some() {
                        items.push(sel_ref);
                    } else {
                        for desc in doc.dom.descendants_of(sel_ref).take(512) {
                            if scene.get(desc.referent()).is_some() {
                                items.push(desc.referent());
                            }
                        }
                    }
                }
                if !items.is_empty() {
                    extra_highlights.push(rustudio_render::highlight::HighlightDraw {
                        items,
                        fill: [color[0], color[1], color[2], 0.25],
                        outline: [color[0], color[1], color[2], 1.0],
                        on_top: false,
                        outline_px: 0.0,
                        include_invisible: false,
                    });
                }
            };

        let mut best_collabs: Vec<((u8, u64), rbx_dom_weak::types::Ref)> = live
            .collaborators
            .iter()
            .filter_map(|&r| {
                let inst = self.game.doc.dom.get_by_ref(r)?;
                let has_cf = matches!(
                    inst.properties.get(&"CFrame".into()),
                    Some(rbx_types::Variant::CFrame(_))
                );
                let has_col = matches!(
                    inst.properties.get(&"CollaboratorColor3".into()),
                    Some(rbx_types::Variant::Color3(_))
                );
                let not_idle = !matches!(
                    inst.properties.get(&"IsIdle".into()),
                    Some(rbx_types::Variant::Bool(true))
                );
                let score = (u8::from(not_idle) * 4) + (u8::from(has_cf) * 2) + u8::from(has_col);
                let sid = live.model.server_id(r).unwrap_or(0);
                Some(((score, sid), r))
            })
            .collect();
        best_collabs.sort_by(|a, b| b.0.cmp(&a.0));

        for (_, reference) in best_collabs {
            let Some(inst) = self.game.doc.dom.get_by_ref(reference) else { continue; };
            // Studio 0.748 CloudEditAdornable: skip local player.
            let user = inst.properties.get(&"UserId".into()).and_then(|v| match v {
                rbx_types::Variant::Int64(id) if *id > 0 => Some(*id as u64),
                rbx_types::Variant::Int32(id) if *id > 0 => Some(*id as u64),
                _ => None,
            });
            if user.is_some() && user == live.owner_user {
                continue;
            }
            if let Some(uid) = user {
                if !seen_users.insert(uid) {
                    continue;
                }
            }
            let collab_name = match inst.properties.get(&"Username".into()) {
                Some(rbx_types::Variant::String(s)) if !s.is_empty() => s.as_str(),
                _ => inst.name.as_str(),
            };
            let matched_player = Self::live_player_for(&self.game.doc.dom, live, user, collab_name);
            let player_server_id = matched_player.map(|(pid, _)| pid);
            let player_inst = matched_player.map(|(_, p)| p);
            if let Some(pid) = player_server_id {
                seen_players.insert(pid);
            }
            // Skip idle collaborators before adding selection highlights or 3D camera gizmos.
            let is_idle = match inst.properties.get(&"IsIdle".into()) {
                Some(rbx_types::Variant::Bool(b)) => *b,
                _ => player_inst.is_some_and(|p| matches!(
                    p.properties.get(&"CloudEditPlayerActive".into()),
                    Some(rbx_types::Variant::Bool(false))
                )),
            };
            if is_idle {
                continue;
            }
            let color = match inst.properties.get(&"CollaboratorColor3".into()) {
                Some(rbx_types::Variant::Color3(c)) => [c.r, c.g, c.b],
                _ => [80.0 / 255.0, 190.0 / 255.0, 1.0],
            };
            // Collaborator selection highlight: occluded, 25% fill alpha, solid outline.
            if let Some(selection) = player_server_id.and_then(|id| live.selections.get(&id)) {
                push_selection_highlight(
                    &self.game.doc,
                    &self.game.scene,
                    &mut self.game.extra_highlights,
                    selection,
                    color,
                );
            }
            // Studio 0.748: reads Player.CloudEditCameraCoordinateFrame,
            // falling back to Collaborator.CFrame if the Player lacks it.
            let cframe = player_inst
                .and_then(|p| match p.properties.get(&"CloudEditCameraCoordinateFrame".into()) {
                    Some(rbx_types::Variant::CFrame(cf)) => Some(*cf),
                    _ => None,
                })
                .or_else(|| match inst.properties.get(&"CFrame".into()) {
                    Some(rbx_types::Variant::CFrame(cf)) => Some(*cf),
                    _ => None,
                });
            let Some(frame) = cframe else { continue; };
            let xf = rustudio_core::math::Xform::from_cframe(&frame);
            let name = player_inst
                .map(|p| p.name.clone())
                .unwrap_or_else(|| collab_name.to_string());
            let dist_sq = (xf.pos - self.game.cam.pos).length_squared();
            entries.push((dist_sq, xf, color, name));
        }

        // Fallback: also render any active remote Player that didn't match a Collaborator.
        for (&pid, &uid) in &live.players {
            if Some(uid) == live.owner_user || seen_players.contains(&pid) || seen_users.contains(&uid) {
                continue;
            }
            let Some(player_inst) = live
                .model
                .reference(pid)
                .and_then(|r| self.game.doc.dom.get_by_ref(r))
            else {
                continue;
            };
            if matches!(
                player_inst.properties.get(&"CloudEditPlayerActive".into()),
                Some(rbx_types::Variant::Bool(false))
            ) {
                continue;
            }
            let color = [80.0 / 255.0, 190.0 / 255.0, 1.0];
            if let Some(selection) = live.selections.get(&pid) {
                push_selection_highlight(
                    &self.game.doc,
                    &self.game.scene,
                    &mut self.game.extra_highlights,
                    selection,
                    color,
                );
            }
            let Some(rbx_types::Variant::CFrame(frame)) =
                player_inst.properties.get(&"CloudEditCameraCoordinateFrame".into())
            else {
                continue;
            };
            let xf = rustudio_core::math::Xform::from_cframe(frame);
            let dist_sq = (xf.pos - self.game.cam.pos).length_squared();
            entries.push((dist_sq, xf, color, player_inst.name.clone()));
        }

        // Far-to-near for translucent gizmos.
        entries.sort_by(|a, b| b.0.total_cmp(&a.0));
        for (_, xf, color, name) in entries {
            self.game.extra_adorn.extend(rustudio_render::adorn::collaborator_camera_draws(xf, color));
            self.cloud.collaborator_labels.push((xf.pos, name));
        }
    }

    /// Test/visual-check hook: `RUSTUDIO_DEBUG_COLLABORATORS` injects fake
    /// collaborators without a live Team Create session.
    /// Format (semicolon-separated entries):
    /// `name,x,y,z,yaw_deg,pitch_deg,r,g,b[,idle[,select_part_name]]`
    fn collect_debug_collaborators(&mut self) {
        let Ok(spec) = std::env::var("RUSTUDIO_DEBUG_COLLABORATORS") else { return; };
        if spec.trim().is_empty() {
            return;
        }
        let mut entries: Vec<(f32, rustudio_core::math::Xform, [f32; 3], String)> = Vec::new();
        for raw in spec.split(';') {
            let parts: Vec<&str> = raw.split(',').map(str::trim).collect();
            if parts.len() < 9 {
                continue;
            }
            let name = parts[0].to_string();
            let (Ok(x), Ok(y), Ok(z), Ok(yaw), Ok(pitch), Ok(r), Ok(g), Ok(b)) = (
                parts[1].parse::<f32>(),
                parts[2].parse::<f32>(),
                parts[3].parse::<f32>(),
                parts[4].parse::<f32>(),
                parts[5].parse::<f32>(),
                parts[6].parse::<f32>(),
                parts[7].parse::<f32>(),
                parts[8].parse::<f32>(),
            ) else { continue; };
            let is_idle = parts.get(9).is_some_and(|v| matches!(*v, "1" | "true" | "idle"));
            if is_idle {
                continue;
            }
            let color = [r, g, b];
            if let Some(sel_name) = parts.get(10).filter(|s| !s.is_empty()) {
                if let Some(ws) = self.game.doc.workspace() {
                    let items: Vec<rbx_types::Ref> = self
                        .game
                        .doc
                        .dom
                        .descendants_of(ws)
                        .filter(|i| i.name == *sel_name)
                        .flat_map(|i| {
                            let r = i.referent();
                            if self.game.scene.get(r).is_some() {
                                vec![r]
                            } else {
                                self.game
                                    .doc
                                    .dom
                                    .descendants_of(r)
                                    .filter_map(|d| self.game.scene.get(d.referent()).map(|_| d.referent()))
                                    .collect()
                            }
                        })
                        .collect();
                    if !items.is_empty() {
                        self.game.extra_highlights.push(rustudio_render::highlight::HighlightDraw {
                            items,
                            fill: [color[0], color[1], color[2], 0.25],
                            outline: [color[0], color[1], color[2], 1.0],
                            on_top: false,
                            outline_px: 0.0,
                            include_invisible: false,
                        });
                    }
                }
            }
            let rot = glam::Mat3::from_euler(glam::EulerRot::YXZ, yaw.to_radians(), pitch.to_radians(), 0.0);
            let xf = rustudio_core::math::Xform { pos: glam::Vec3::new(x, y, z), rot };
            let dist_sq = (xf.pos - self.game.cam.pos).length_squared();
            entries.push((dist_sq, xf, color, name));
        }
        entries.sort_by(|a, b| b.0.total_cmp(&a.0));
        for (_, xf, color, name) in entries {
            self.game.extra_adorn.extend(rustudio_render::adorn::collaborator_camera_draws(xf, color));
            self.cloud.collaborator_labels.push((xf.pos, name));
        }
    }

    fn fail_live_save(&mut self, live: &mut LiveView, error: impl Into<String>) {
        if let Some(save) = live.save_pending.take() {
            let error = error.into();
            let place_name = live.origin.as_ref().map(|o| o.name.clone())
                .or_else(|| self.game.doc.cloud.as_ref().map(|o| o.name.clone()))
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| format!("Place {}", live.place));
            self.system(format_cloud_save_failed(save.vt, &place_name));
            self.error(error.clone());
            if save.from_dialog && self.cloud_upload_mode().is_some() {
                self.cloud.upload_result = Some(Err(error));
            }
        }
    }

    pub fn open_roblox_destination(&mut self, vt: VersionType) {
        if let Err(error) = self.check_cloud_submission() {
            self.warn(error);
            return;
        }
        self.cloud.upload_mode = Some((self.game.doc.id, vt));
        self.cloud.upload_result = None;
    }

    pub fn cloud_upload_mode(&self) -> Option<VersionType> {
        self.cloud.upload_mode.filter(|(doc, _)| *doc == self.game.doc.id).map(|(_, vt)| vt)
    }

    pub fn cloud_upload_pending(&self) -> bool {
        self.cloud.save_pending || self.cloud.live.as_ref().is_some_and(|live|
            live.document_id == Some(self.game.doc.id) && live.save_pending.is_some())
    }

    pub fn cloud_upload_result(&self) -> Option<&Result<Option<u64>, String>> {
        self.cloud_upload_mode()?;
        self.cloud.upload_result.as_ref()
    }

    pub fn submit_cloud_upload(&mut self, universe: u64, place: u64, vt: VersionType) -> Result<(), String> {
        self.check_cloud_submission()?;
        if self.cloud_upload_mode() != Some(vt) {
            return Err("Reopen the Roblox destination dialog for this document".into());
        }
        if universe == 0 || place == 0 {
            return Err("Universe and place IDs must be positive numbers".into());
        }

        let target = self.live_team_create_ids().or_else(|| self.game.doc.cloud.as_ref()
            .map(|origin| (origin.universe_id, origin.place_id)));
        if let Some((linked_universe, linked_place)) = target {
            if place == linked_place {
                if universe != linked_universe {
                    return Err("The selected place belongs to a different universe".into());
                }
                return self.save_linked_cloud(vt, false, true);
            }
        }
        self.start_cloud_save(universe, place, vt, false, true, None);
        Ok(())
    }

    fn check_cloud_submission(&self) -> Result<(), String> {
        if self.game.doc.kind != DocKind::Place {
            return Err("Open a place (.rbxl) to save or publish to Roblox".into());
        }
        if self.game.play.is_some() {
            return Err("Stop the play session before saving to Roblox".into());
        }
        if self.cloud_upload_pending() {
            return Err("A Place Publish / Save is already in progress".into());
        }
        Ok(())
    }

    /// Ctrl+S / Save to Roblox / Publish for a document opened from Roblox.
    pub fn save_cloud(&mut self, vt: VersionType, overwrite: bool) {
        if let Err(error) = self.save_linked_cloud(vt, overwrite, false) {
            self.warn(error);
        }
    }

    fn save_linked_cloud(&mut self, vt: VersionType, overwrite: bool, from_dialog: bool) -> Result<(), String> {
        self.check_cloud_submission()?;
        if let Some(live) = self.cloud.live.as_mut().filter(|live| live.document_id == Some(self.game.doc.id)) {
            if live.sync_failed {
                return Err("Some local edits have not synchronized; retain a local copy and reopen the live place before saving".into());
            }
            if live.drafts.has_unsubmitted() {
                return Err("Commit or discard your script drafts before saving the live place".into());
            }
            live.save_pending = Some(LiveSave { revision: self.game.doc.revision, vt, from_dialog, sent: None, attempts: 0 });
            if from_dialog {
                self.cloud.upload_result = None;
            }
            // MESSAGE_SYSTEM purple status line.
            self.system(if vt == VersionType::Published {
                "Sent message to server to publish."
            } else {
                "Saving to Roblox..."
            });
            return Ok(());
        }
        let origin = self.game.doc.cloud.clone().ok_or("This place has no Roblox destination")?;
        if origin.team_create == Some(true) && !origin.local_copy {
            return Err("The Team Create session disconnected. Save a local copy to preserve your edits, then reopen the live place.".into());
        }
        self.start_cloud_save(origin.universe_id, origin.place_id, vt, overwrite, from_dialog, Some(origin));
        Ok(())
    }

    fn start_cloud_save(
        &mut self, universe: u64, place: u64, vt: VersionType, overwrite: bool, from_dialog: bool,
        origin: Option<CloudOrigin>,
    ) {
        let is_save_as = origin.is_none();
        let relink = is_save_as && self.live_team_create_ids().is_none();
        let source_place_name = self.cloud.live.as_ref()
            .filter(|live| live.document_id == Some(self.game.doc.id))
            .and_then(|live| live.origin.as_ref().map(|o| o.name.clone()))
            .or_else(|| self.game.doc.cloud.as_ref().map(|o| o.name.clone()))
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| {
                self.game.doc.title
                    .strip_suffix(" (Live)")
                    .or_else(|| self.game.doc.title.strip_suffix(" (local copy)"))
                    .unwrap_or(&self.game.doc.title)
                    .to_string()
            });
        let job = SaveJob {
            document: self.game.doc.id,
            revision: self.game.doc.revision,
            universe,
            place,
            vt,
            from_dialog,
            is_save_as,
            relink,
            source_place_name,
            origin,
        };
        if from_dialog {
            self.cloud.upload_result = None;
        }
        // MESSAGE_SYSTEM purple status line.
        self.system("Saving to Roblox...");
        self.cloud.start_save(self.game.account.shared_client(), &self.game.doc, job, overwrite);
    }

    fn finish_cloud_save(&mut self, job: SaveJob, result: Result<SaveOutcome, String>) {
        self.cloud.save_pending = false;
        let current = self.game.doc.id == job.document;
        let place_name = job.origin.as_ref()
            .map(|o| o.name.as_str())
            .filter(|s| !s.is_empty())
            .or_else(|| (!job.is_save_as && !job.source_place_name.is_empty()).then_some(job.source_place_name.as_str()))
            .map(str::to_string)
            .unwrap_or_else(|| format!("Place {}", job.place));
        let game_name = job.origin.as_ref()
            .map(|o| o.experience.as_str())
            .unwrap_or("")
            .to_string();
        match result {
            Ok(SaveOutcome::Saved { version }) => {
                self.cloud.last_saved = Some((version, job.vt));
                let moved = current && job.relink && self.live_team_create_ids().is_none() && job.origin.is_some();
                let still_editing = (job.is_save_as && !moved && !job.source_place_name.is_empty())
                    .then_some(job.source_place_name.as_str());
                self.system(format_cloud_save_message(
                    job.vt,
                    &place_name,
                    &game_name,
                    job.is_save_as,
                    still_editing,
                ));
                if current {
                    if job.relink && self.live_team_create_ids().is_none() {
                        if let Some(origin) = job.origin {
                            self.game.doc.title.clone_from(&origin.name);
                            self.game.doc.cloud = Some(origin);
                            self.cloud.status = None;
                            self.game.doc.mark_saved_at(job.revision);
                        }
                    } else if let Some(origin) = self.game.doc.cloud.as_mut().filter(|origin|
                        (origin.universe_id, origin.place_id) == (job.universe, job.place))
                    {
                        origin.version = version;
                        self.game.doc.mark_saved_at(job.revision);
                    }
                    if job.from_dialog && self.cloud_upload_mode().is_some() {
                        self.cloud.upload_result = Some(Ok(Some(version)));
                    }
                }
            }
            Ok(SaveOutcome::Conflict { opened, server }) => {
                let error = format!("Roblox has a newer version of place {} (opened {opened}, server {server})", job.place);
                self.warn(error.clone());
                if current {
                    self.cloud.conflict = Some(Conflict { opened, server, vt: job.vt });
                    self.cloud.conflict_from_dialog = job.from_dialog;
                    if job.from_dialog && self.cloud_upload_mode().is_some() {
                        self.cloud.upload_result = Some(Err(error));
                    }
                }
            }
            Err(error) => {
                // MESSAGE_SYSTEM purple failure line, followed by the detailed error reason.
                self.system(format_cloud_save_failed(job.vt, &place_name));
                if job.vt == VersionType::Published {
                    self.error(format!("Error while publishing: {error}"));
                } else {
                    self.error(error.clone());
                }
                if current {
                    if job.from_dialog && self.cloud_upload_mode().is_some() {
                        self.cloud.upload_result = Some(Err(error));
                    } else {
                        self.cloud.save_error = Some(error);
                    }
                }
            }
        }
    }

    pub fn close_cloud_upload(&mut self) {
        self.cloud.upload_mode = None;
        self.cloud.upload_result = None;
    }

    pub(crate) fn reset_cloud_save_dialogs(&mut self) {
        self.close_cloud_upload();
        self.cloud.conflict = None;
        self.cloud.save_error = None;
        self.cloud.confirm_copy_save = None;
        self.cloud.live_reconnect = None;
    }

    pub fn cloud_windows(&mut self, ctx: &egui::Context) {
        self.cloud_poll(ctx);
        self.live_reconnect_tick(ctx);
        self.live_collaborators_window(ctx);
        self.picker_window(ctx);
        self.place_info_window(ctx);
        self.conflict_modal(ctx);
        self.copy_save_modal(ctx);
        self.tc_confirm_modal(ctx);
        self.save_error_modal(ctx);
        self.join_modal(ctx);
    }

    fn live_reconnect_tick(&mut self, ctx: &egui::Context) {
        let Some(mut rec) = self.cloud.live_reconnect.take() else { return };
        if self.game.doc.id != rec.doc_id || self.cloud.live.is_some() {
            return;
        }
        if self.cloud.join.is_some() {
            self.cloud.live_reconnect = Some(rec);
            return;
        }
        if rec.ask_dirty_choice {
            let mut choice: Option<bool> = None;
            egui::Modal::new(egui::Id::new("tc_reconnect_dirty")).show(ctx, |ui| {
                ui.label(egui::RichText::new("Rejoin Team Create with unsaved local edits?").strong());
                ui.label("Your local copy has unsaved edits since the disconnect. Rejoining replaces the view with the server's copy (a local backup will be parked in Auto Saves).");
                ui.horizontal(|ui| {
                    if ui.button("Take server's (backup local)").clicked() {
                        choice = Some(true);
                    }
                    if ui.button("Keep local copy").clicked() {
                        choice = Some(false);
                    }
                });
            });
            match choice {
                Some(true) => {
                    let (dom, roots) = self.game.doc.save_snapshot();
                    let stem = crate::autosave::autosave_stem(&format!("{}-tc-backup", self.game.doc.title), std::process::id());
                    let _ = crate::autosave::write_autosave_to_dir(
                        &crate::autosave::dir(),
                        &stem,
                        &dom,
                        &roots,
                        &self.game.doc.title,
                        self.game.doc.path.clone(),
                        std::process::id(),
                    );
                    self.info(format!("Reconnecting to Team Create (attempt {}/{MAX_LIVE_RECONNECT_ATTEMPTS})…", rec.attempt));
                    self.open_team_create(rec.universe, rec.place);
                    return;
                }
                Some(false) => {
                    self.info("Kept local copy; Team Create auto-reconnect cancelled");
                    return;
                }
                None => {
                    self.cloud.live_reconnect = Some(rec);
                    return;
                }
            }
        }

        let mut cancel = false;
        egui::Area::new(egui::Id::new("tc_reconnect_banner"))
            .anchor(egui::Align2::CENTER_TOP, [0.0, 38.0])
            .show(ctx, |ui| {
                egui::Frame::popup(ui.style()).show(ui, |ui| {
                    ui.horizontal(|ui| {
                        ui.label(format!(
                            "Reconnecting to Team Create… (attempt {}/{MAX_LIVE_RECONNECT_ATTEMPTS})",
                            rec.attempt
                        ));
                        if ui.button("Cancel").clicked() {
                            cancel = true;
                        }
                    });
                });
            });
        if cancel {
            self.info("Team Create auto-reconnect cancelled; local copy remains editable");
            return;
        }

        let now = std::time::Instant::now();
        if now >= rec.next_at {
            if self.game.doc.dirty() {
                rec.ask_dirty_choice = true;
                self.cloud.live_reconnect = Some(rec);
                ctx.request_repaint();
                return;
            }
            if rec.attempt >= MAX_LIVE_RECONNECT_ATTEMPTS {
                self.warn("Could not reconnect to Team Create after 5 attempts; your local copy remains editable");
                return;
            }
            self.info(format!(
                "Reconnecting to Team Create (attempt {}/{MAX_LIVE_RECONNECT_ATTEMPTS})…",
                rec.attempt
            ));
            let next_attempt = rec.attempt + 1;
            let delay = reconnect_backoff_secs(rec.attempt);
            rec.attempt = next_attempt;
            rec.next_at = now + std::time::Duration::from_secs(delay);
            self.open_team_create(rec.universe, rec.place);
        }
        ctx.request_repaint_after(std::time::Duration::from_millis(250));
        self.cloud.live_reconnect = Some(rec);
    }

    pub(crate) fn begin_team_create_join(&mut self, o: CloudOrigin) {
        let j = self.cloud.join.get_or_insert_with(|| crate::join_ui::JoinProgress::new(o.place_id));
        j.found(o.universe_id, &o.name, &o.experience);
        let api = self.cloud.factory(self.game.account.shared_client());
        self.cloud.request_icons(api, vec![o.universe_id]);
        self.info(format!(
            "Team Create is on for {} (universe {}): joining the live session",
            o.experience, o.universe_id
        ));
        self.cloud.live_origin = Some(o.clone());
        self.open_team_create(o.universe_id, o.place_id);
    }

    fn tc_confirm_modal(&mut self, ctx: &egui::Context) {
        let Some(origin) = self.cloud.tc_confirm.clone() else { return; };
        let mut choice: Option<&str> = None;
        egui::Window::new("Team Create Warning")
            .id(egui::Id::new("tc_confirm_modal"))
            .collapsible(false)
            .resizable(false)
            .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
            .fixed_size([440.0, 0.0])
            .show(ctx, |ui| {
                ui.label(
                    egui::RichText::new(format!(
                        "\"{}\" has Team Create enabled.",
                        origin.experience
                    ))
                    .strong(),
                );
                ui.add_space(6.0);
                ui.label(
                    "Joining a live Team Create session from Rustudio uses an unofficial implementation \
                     of Roblox's live replication protocol. Using it may risk account moderation or \
                     unexpected sync issues compared to opening a local copy.",
                );
                ui.add_space(8.0);
                ui.checkbox(&mut self.cloud.tc_dont_show_again, "Don't show this warning again");
                ui.add_space(10.0);
                ui.horizontal(|ui| {
                    if ui.button("Open Local Copy (Safe)").clicked() {
                        choice = Some("copy");
                    }
                    if ui
                        .add(
                            egui::Button::new(
                                egui::RichText::new("Join Live Session Anyway")
                                    .color(egui::Color32::from_rgb(255, 200, 140)),
                            ),
                        )
                        .clicked()
                    {
                        choice = Some("join");
                    }
                    if ui.button("Cancel").clicked() {
                        choice = Some("cancel");
                    }
                });
            });
        match choice {
            Some("join") => {
                self.cloud.tc_confirm = None;
                self.cloud.tc_risk_accepted = true;
                if self.cloud.tc_dont_show_again {
                    persist_tc_warning_accepted();
                }
                self.begin_team_create_join(origin);
            }
            Some("copy") => {
                self.cloud.tc_confirm = None;
                self.perform_open_cloud(origin.place_id, None, true);
            }
            Some("cancel") => {
                self.cloud.tc_confirm = None;
            }
            _ => {}
        }
    }

    fn live_collaborators_window(&mut self, ctx: &egui::Context) {
        self.collaborate_window(ctx);
    }

    pub(crate) fn live_universe_and_origin(&self) -> (Option<u64>, Option<CloudOrigin>) {
        let origin = self
            .cloud
            .live_origin
            .clone()
            .or_else(|| self.game.doc.cloud.clone());
        let universe = self
            .cloud
            .live
            .as_ref()
            .map(|l| l.universe)
            .or_else(|| origin.as_ref().map(|o| o.universe_id));
        (universe, origin)
    }

    pub(crate) fn live_peer_infos(&self) -> Vec<LivePeerInfo> {
        let Some(live) = self.cloud.live.as_ref() else {
            return Vec::new();
        };
        let mut best_collabs: Vec<((u8, u64), rbx_dom_weak::types::Ref)> = live
            .collaborators
            .iter()
            .filter_map(|&r| {
                let inst = self.game.doc.dom.get_by_ref(r)?;
                let has_cf = matches!(
                    inst.properties.get(&"CFrame".into()),
                    Some(rbx_types::Variant::CFrame(_))
                );
                let has_col = matches!(
                    inst.properties.get(&"CollaboratorColor3".into()),
                    Some(rbx_types::Variant::Color3(_))
                );
                let not_idle = !matches!(
                    inst.properties.get(&"IsIdle".into()),
                    Some(rbx_types::Variant::Bool(true))
                );
                let score = (u8::from(not_idle) * 4) + (u8::from(has_cf) * 2) + u8::from(has_col);
                let sid = live.model.server_id(r).unwrap_or(0);
                Some(((score, sid), r))
            })
            .collect();
        best_collabs.sort_by(|a, b| b.0.cmp(&a.0));
        let mut seen_users: std::collections::HashSet<u64> = std::collections::HashSet::new();
        let mut seen_names: std::collections::HashSet<String> = std::collections::HashSet::new();
        let mut out = Vec::new();
        for (_, r) in best_collabs {
            let Some(inst) = self.game.doc.dom.get_by_ref(r) else { continue; };
            let user_opt = match inst.properties.get(&"UserId".into()) {
                Some(rbx_types::Variant::Int64(v)) if *v > 0 => Some(*v as u64),
                Some(rbx_types::Variant::Int32(v)) if *v > 0 => Some(*v as u64),
                _ => None,
            };
            let collab_name = match inst.properties.get(&"Username".into()) {
                Some(rbx_types::Variant::String(v)) if !v.is_empty() => v.clone(),
                _ => inst.name.clone(),
            };
            if let Some(u) = user_opt {
                if !seen_users.insert(u) {
                    continue;
                }
            } else if !seen_names.insert(collab_name.to_ascii_lowercase()) {
                continue;
            }
            let user_id = user_opt.unwrap_or(0);
            let is_self = user_opt.is_some() && user_opt == live.owner_user;
            let player_inst =
                Self::live_player_for(&self.game.doc.dom, live, user_opt, &collab_name)
                    .map(|(_, p)| p);
            let name = player_inst.map(|p| p.name.clone()).unwrap_or(collab_name);
            let cframe = player_inst
                .and_then(|p| match p.properties.get(&"CloudEditCameraCoordinateFrame".into()) {
                    Some(rbx_types::Variant::CFrame(v)) => Some(*v),
                    _ => None,
                })
                .or_else(|| match inst.properties.get(&"CFrame".into()) {
                    Some(rbx_types::Variant::CFrame(v)) => Some(*v),
                    _ => None,
                });
            let idle = matches!(
                inst.properties.get(&"IsIdle".into()),
                Some(rbx_types::Variant::Bool(true))
            );
            let script_guid = match inst.properties.get(&"CurDocGUID".into()) {
                Some(rbx_types::Variant::String(v)) => v.clone(),
                _ => String::new(),
            };
            let script_line = match inst.properties.get(&"CurScriptLineNumber".into()) {
                Some(rbx_types::Variant::Int64(v)) => *v,
                Some(rbx_types::Variant::Int32(v)) => i64::from(*v),
                _ => 0,
            };
            out.push(LivePeerInfo {
                user_id,
                name,
                is_self,
                cframe,
                idle,
                script_guid,
                script_line,
            });
        }
        for (&pid, &uid) in &live.players {
            if !seen_users.insert(uid) {
                continue;
            }
            let Some(p) = live
                .model
                .reference(pid)
                .and_then(|r| self.game.doc.dom.get_by_ref(r))
            else {
                continue;
            };
            let is_self = Some(uid) == live.owner_user;
            let cframe = match p.properties.get(&"CloudEditCameraCoordinateFrame".into()) {
                Some(rbx_types::Variant::CFrame(v)) => Some(*v),
                _ => None,
            };
            let idle = matches!(
                p.properties.get(&"CloudEditPlayerActive".into()),
                Some(rbx_types::Variant::Bool(false))
            );
            out.push(LivePeerInfo {
                user_id: uid,
                name: p.name.clone(),
                is_self,
                cframe,
                idle,
                script_guid: String::new(),
                script_line: 0,
            });
        }
        out
    }

    pub(crate) fn fly_to_cframe(&mut self, frame: rbx_types::CFrame) {
        self.game.cam.pos = glam::Vec3::new(frame.position.x, frame.position.y, frame.position.z);
        let m = frame.orientation;
        self.game.cam.set_rotation(glam::Mat3::from_cols_array(&[
            m.x.x, m.y.x, m.z.x, m.x.y, m.y.y, m.z.y, m.x.z, m.y.z, m.z.z,
        ]));
        self.game.cam.focus = self.game.cam.pos + self.game.cam.forward() * 32.0;
    }

    pub(crate) fn open_script_by_guid(&mut self, guid: &str, line: Option<usize>) {
        if let Some(reference) = self
            .game
            .doc
            .dom
            .descendants()
            .find(|i| {
                matches!(
                    i.properties.get(&"ScriptGuid".into()),
                    Some(rbx_types::Variant::String(g)) if g == guid
                )
            })
            .map(|i| i.referent())
        {
            self.open_script.push(reference);
            if let Some(ln) = line.filter(|&l| l > 0) {
                self.scripts.goto.insert(reference, ln);
            }
        }
    }

    pub(crate) fn join_current_team_create(&mut self) {
        if let Some(origin) = self
            .cloud
            .live_origin
            .clone()
            .or_else(|| self.game.doc.cloud.clone())
        {
            self.request(PendingAction::JoinTeamCreate(origin));
        }
    }

    pub(crate) fn reconnect_team_create(&mut self, universe: u64, place: u64) {
        self.cloud.ended_live = None;
        self.open_team_create(universe, place);
    }

    fn conflict_modal(&mut self, ctx: &egui::Context) {
        let Some(c) = self.cloud.conflict else { return };
        let mut pick: Option<u8> = None;
        egui::Modal::new(egui::Id::new("cloud_conflict")).show(ctx, |ui| {
            ui.set_max_width(440.0);
            ui.label(RichText::new("Someone saved this place since you opened it").strong());
            ui.label(format!(
                "You opened version {}; Roblox now has version {}. Saving now replaces their changes with yours.",
                c.opened, c.server
            ));
            if self.cloud.status.as_ref().is_some_and(|(_, s)| s.enabled == Some(true)) {
                ui.label(
                    RichText::new("Team Create is on for this experience. Reopen the live session to merge current changes.")
                        .small()
                        .color(theme::warn()),
                );
            }
            ui.horizontal(|ui| {
                if ui.button("Overwrite").on_hover_text("Save your version on top of theirs").clicked() {
                    pick = Some(0);
                }
                if ui
                    .button(format!("Download version {}", c.server))
                    .on_hover_text("Open Roblox's newer version (your unsaved changes are discarded)")
                    .clicked()
                {
                    pick = Some(1);
                }
                if ui.button("Cancel").clicked() {
                    pick = Some(2);
                }
            });
        });
        match pick {
            Some(0) => {
                self.cloud.conflict = None;
                if let Err(error) = self.save_linked_cloud(c.vt, true, self.cloud.conflict_from_dialog) {
                    self.warn(error.clone());
                    if self.cloud.conflict_from_dialog {
                        self.cloud.upload_result = Some(Err(error));
                    }
                }
            }
            Some(1) => {
                self.cloud.conflict = None;
                if let Some(p) = self.game.doc.cloud.as_ref().map(|o| o.place_id) {
                    // The person chose to drop their changes.
                    let copy = self.game.doc.cloud.as_ref().is_some_and(|o| o.local_copy);
                    self.perform_open_cloud(p, Some(c.server), copy);
                }
            }
            Some(_) => self.cloud.conflict = None,
            None => {}
        }
    }

    /// Save to Roblox for a local copy of a Team Create place: only when
    /// the person says so.
    fn copy_save_modal(&mut self, ctx: &egui::Context) {
        let Some(vt) = self.cloud.confirm_copy_save else { return };
        let exp = self.game.doc.cloud.as_ref().map(|o| o.experience.clone()).unwrap_or_default();
        let mut pick: Option<bool> = None;
        egui::Modal::new(egui::Id::new("cloud_copy_save")).show(ctx, |ui| {
            ui.set_max_width(460.0);
            ui.label(RichText::new("This is a local copy").strong());
            ui.label(format!(
                "Team Create is on for {exp}: others may be editing it live. {} this copy replaces the server copy with yours (Roblox's version is checked first).",
                if vt == VersionType::Published { "Publishing" } else { "Saving" }
            ));
            ui.horizontal(|ui| {
                let label = if vt == VersionType::Published { "Publish to Roblox anyway" } else { "Save to Roblox anyway" };
                if ui.button(label).clicked() {
                    pick = Some(true);
                }
                if ui.button("Cancel").clicked() {
                    pick = Some(false);
                }
            });
        });
        if let Some(go) = pick {
            self.cloud.confirm_copy_save = None;
            if go {
                self.save_cloud(vt, false);
            }
        }
    }

    fn save_error_modal(&mut self, ctx: &egui::Context) {
        let Some(e) = self.cloud.save_error.clone() else { return };
        let mut close = false;
        let mut save_as = false;
        egui::Modal::new(egui::Id::new("cloud_save_error")).show(ctx, |ui| {
            ui.set_max_width(460.0);
            ui.label(RichText::new("Not saved to Roblox").strong());
            ui.label(&e);
            ui.horizontal(|ui| {
                if ui.button("Save to File As…").clicked() {
                    save_as = true;
                }
                if ui.button("OK").clicked() {
                    close = true;
                }
            });
        });
        if close || save_as {
            self.cloud.save_error = None;
        }
        if save_as {
            self.save_as();
        }
    }

    /// File > Experience Settings: Studio's full Game Settings dialog (`src/game_settings_ui.rs`).
    fn place_info_window(&mut self, ctx: &egui::Context) {
        self.game_settings_window(ctx);
    }

    fn picker_window(&mut self, ctx: &egui::Context) {
        if !self.cloud.open {
            return;
        }
        self.game.account.restore();
        let mut open = true;
        let mut todo: Vec<PickerDo> = Vec::new();
        egui::Window::new("Open from Roblox")
            .open(&mut open)
            .default_width(600.0)
            .default_height(520.0)
            .resizable(true)
            .show(ctx, |ui| self.picker_contents(ui, &mut todo));
        if !open {
            self.cloud.open = false;
        }
        let client = self.game.account.shared_client();
        for t in todo {
            match t {
                PickerDo::Tab(tab) => {
                    self.cloud.tab = tab;
                    let empty = match tab {
                        PickerTab::Recent => true,
                        PickerTab::Mine => !self.cloud.lists.contains_key(&ExperienceSource::Mine),
                        PickerTab::Shared => !self.cloud.lists.contains_key(&ExperienceSource::Shared),
                        PickerTab::Groups => self.cloud.groups.is_none(),
                    };
                    if empty {
                        self.cloud.refresh(client.clone(), tab);
                    }
                }
                PickerDo::Refresh => {
                    let tab = self.cloud.tab;
                    self.cloud.refresh(client.clone(), tab);
                    if tab == PickerTab::Groups {
                        self.cloud.lists.retain(|s, _| !matches!(s, ExperienceSource::Group(_)));
                    }
                }
                PickerDo::Group(g) => {
                    self.cloud.group_sel = Some(g);
                    if !self.cloud.lists.contains_key(&ExperienceSource::Group(g)) {
                        self.cloud.load_group(client.clone(), g);
                    }
                }
                PickerDo::Expand(u) => {
                    if !self.cloud.expanded.remove(&u) {
                        self.cloud.expanded.insert(u);
                        if !self.cloud.places.contains_key(&u) {
                            self.cloud.load_places(client.clone(), u);
                        }
                    }
                }
                PickerDo::Icons(ids) => {
                    let api = self.cloud.factory(client.clone());
                    self.cloud.request_icons(api, ids);
                }
                PickerDo::More(src) => {
                    let api = self.cloud.factory(client.clone());
                    self.cloud.load_page(api, src);
                }
                PickerDo::Versions(p, name) => {
                    self.cloud.versions_of = Some((p, name));
                    self.cloud.version_input.clear();
                    if !self.cloud.versions.contains_key(&p) {
                        self.cloud.load_versions(client.clone(), p);
                    }
                }
                PickerDo::Open(p, v) => self.open_cloud(p, v, false),
                PickerDo::Forget(p) => {
                    let _ = self.cloud.cache.forget(p);
                }
                PickerDo::Account => self.game.account.open = true,
            }
        }
    }

    fn picker_contents(&mut self, ui: &mut egui::Ui, todo: &mut Vec<PickerDo>) {
        let signed = self.game.account.signed_in();
        let c = &mut self.cloud;
        ui.horizontal(|ui| {
            for t in PickerTab::ALL {
                if ui.selectable_label(c.tab == t, t.label()).clicked() {
                    todo.push(PickerDo::Tab(t));
                }
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui.add_enabled(!c.busy(), egui::Button::new("Refresh")).clicked() {
                    todo.push(PickerDo::Refresh);
                }
                if c.busy() {
                    ui.spinner();
                }
            });
        });
        if !signed {
            ui.horizontal(|ui| {
                ui.label(
                    RichText::new(format!("{}: only places cached on this computer open.", self.game.account.status_short()))
                        .color(theme::warn()),
                );
                if ui.small_button("Roblox account…").clicked() {
                    todo.push(PickerDo::Account);
                }
            });
        }
        ui.separator();
        let list_h = (ui.available_height() - 150.0).max(160.0);
        egui::ScrollArea::vertical()
            .id_salt("cloud_picker_list")
            .max_height(list_h)
            .auto_shrink([false, false])
            .show(ui, |ui| match c.tab {
                PickerTab::Recent => recent_list(ui, c, todo),
                PickerTab::Mine => experience_list(ui, c, ExperienceSource::Mine, "This account owns no experiences.", todo),
                PickerTab::Shared => experience_list(
                    ui,
                    c,
                    ExperienceSource::Shared,
                    "No experiences are shared with this account (it isn't a collaborator on any).",
                    todo,
                ),
                PickerTab::Groups => match c.groups.clone() {
                    None => {
                        ui.label(RichText::new("Press Refresh to list your groups.").color(theme::text_dim()));
                    }
                    Some(Err(e)) => {
                        ui.label(RichText::new(e).color(theme::warn()));
                    }
                    Some(Ok(groups)) if groups.is_empty() => {
                        let msg = if c.busy() {
                            "Loading…"
                        } else {
                            "This account isn't in any group."
                        };
                        ui.label(RichText::new(msg).color(theme::text_dim()));
                    }
                    Some(Ok(groups)) => {
                        let sel = c.group_sel.and_then(|g| groups.iter().find(|x| x.id == g)).cloned();
                        egui::ComboBox::from_id_salt("cloud_group")
                            .selected_text(sel.as_ref().map(|g| g.name.clone()).unwrap_or_else(|| "Group".into()))
                            .show_ui(ui, |ui| {
                                for g in &groups {
                                    let text = format!("{}  ({}{})", g.name, g.role, if g.can_edit == Some(false) { ", can't edit" } else { "" });
                                    let icon = crate::group_icons::image(ui.ctx(), g.id, 16.0);
                                    if ui
                                        .add(egui::Button::selectable(sel.as_ref().is_some_and(|s| s.id == g.id), (icon, text)))
                                        .clicked()
                                    {
                                        todo.push(PickerDo::Group(g.id));
                                    }
                                }
                            });
                        if let Some(g) = sel {
                            // A role without "Edit group experiences" and no
                            // experience of the group shared with the account.
                            let src = ExperienceSource::Group(g.id);
                            let none = c.lists.get(&src).is_some_and(|p| !p.loading && matches!(&p.list, Some(Ok(v)) if v.is_empty()));
                            if g.can_edit == Some(false) && none {
                                ui.label(
                                    RichText::new(format!(
                                        "Your role in {} is {}: it can't edit the group's experiences. A group owner can give the role the 'Edit group experiences' permission.",
                                        g.name, g.role
                                    ))
                                    .color(theme::warn()),
                                );
                            }
                            if c.lists.contains_key(&src) {
                                experience_list(ui, c, src, "This group has no experiences.", todo);
                            } else {
                                todo.push(PickerDo::Group(g.id));
                            }
                        }
                    }
                },
            });
        ui.separator();
        // A place's versions.
        if let Some((p, name)) = c.versions_of.clone() {
            ui.horizontal(|ui| {
                ui.label(RichText::new(format!("Versions of {name}")).strong());
                let cached = c.cache.cached_versions(p);
                if !cached.is_empty() {
                    let list: Vec<String> = cached.iter().map(|v| v.to_string()).collect();
                    ui.label(RichText::new(format!("(cached here: {})", list.join(", "))).small().color(theme::text_dim()));
                }
            });
            match c.versions.get(&p) {
                Some(Ok(vs)) if vs.is_empty() && c.busy() => {
                    ui.spinner();
                }
                Some(Ok(vs)) => {
                    egui::ScrollArea::vertical().id_salt("cloud_versions").max_height(70.0).show(ui, |ui| {
                        for v in vs {
                            ui.horizontal(|ui| {
                                ui.label(format!(
                                    "Version {}  {}  {}{}",
                                    v.version,
                                    v.created.get(..16).unwrap_or(&v.created).replace('T', " "),
                                    v.kind,
                                    if v.published { "  (published)" } else { "" }
                                ));
                                if ui.small_button("Open").clicked() {
                                    todo.push(PickerDo::Open(p, Some(v.version)));
                                }
                            });
                        }
                    });
                }
                Some(Err(e)) => {
                    ui.label(RichText::new(e).small().color(theme::text_dim()));
                }
                None => {}
            }
            ui.horizontal(|ui| {
                ui.label("Version number:");
                ui.add(egui::TextEdit::singleline(&mut c.version_input).desired_width(70.0));
                let v = c.version_input.trim().parse::<u64>().ok().filter(|v| *v > 0);
                if ui.add_enabled(v.is_some(), egui::Button::new("Open this version")).clicked() {
                    todo.push(PickerDo::Open(p, v));
                }
            });
            ui.separator();
        }
        ui.horizontal(|ui| {
            ui.label("Open by place ID or URL:");
            let r = ui.add(
                egui::TextEdit::singleline(&mut c.url_input)
                    .hint_text("roblox.com/games/… or a place ID")
                    .desired_width(280.0),
            );
            let go = ui.add_enabled(!c.url_input.trim().is_empty(), egui::Button::new("Open")).clicked()
                || (r.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)));
            if go {
                match parse_place_ref(&c.url_input) {
                    Ok(p) => {
                        c.url_error = None;
                        todo.push(PickerDo::Open(p.place_id, None));
                    }
                    Err(e) => c.url_error = Some(e),
                }
            }
        });
        if let Some(e) = c.url_error.as_ref().or(c.open_error.as_ref()) {
            ui.label(RichText::new(e).color(theme::warn()));
        }
    }
}

enum PickerDo {
    Tab(PickerTab),
    Refresh,
    Group(u64),
    Expand(u64),
    Icons(Vec<u64>),
    Versions(u64, String),
    Open(u64, Option<u64>),
    Forget(u64),
    Account,
    More(ExperienceSource),
}

const ICON: f32 = 40.0;

fn icon(ui: &mut egui::Ui, c: &CloudUi, universe: u64) {
    match c.icons.get(&universe) {
        Some(t) => {
            ui.add(egui::Image::new((t.id(), egui::vec2(ICON, ICON))));
        }
        None => {
            let (r, _) = ui.allocate_exact_size(egui::vec2(ICON, ICON), egui::Sense::hover());
            ui.painter().rect_filled(r, 2.0, theme::panel_alt());
        }
    }
}

fn date(iso: &str) -> &str {
    iso.get(..10).unwrap_or(iso)
}

fn experience_list(ui: &mut egui::Ui, c: &CloudUi, src: ExperienceSource, empty: &str, todo: &mut Vec<PickerDo>) {
    let paged = c.lists.get(&src);
    let more = paged.is_some_and(|p| p.more);
    let exps = match paged.and_then(|p| p.list.as_ref()) {
        None => {
            ui.label(RichText::new("Press Refresh to list them.").color(theme::text_dim()));
            return;
        }
        Some(Err(e)) => {
            ui.label(RichText::new(e).color(theme::warn()));
            return;
        }
        Some(Ok(v)) => v,
    };
    if exps.is_empty() {
        let msg = if c.busy() { "Loading…" } else { empty };
        ui.label(RichText::new(msg).color(theme::text_dim()));
        return;
    }
    let h_id = ui.id().with("exp_row_h");
    let row_h = ui.data(|d| d.get_temp::<f32>(h_id).unwrap_or(48.0));
    let mut visible: Vec<u64> = Vec::new();
    for e in exps {
        let expanded = c.expanded.contains(&e.id);
        let probe = egui::Rect::from_min_size(ui.cursor().min, egui::vec2(ui.available_width(), row_h));

        if !expanded && !ui.is_rect_visible(probe) {
            ui.add_space(row_h);
            continue;
        }

        visible.push(e.id);

        let top = ui.cursor().top();

        ui.horizontal(|ui| {
            icon(ui, c, e.id);
            ui.vertical(|ui| {
                ui.label(RichText::new(&e.name).strong());
                ui.label(
                    RichText::new(format!(
                        "by {}{}  ·  universe {}{}{}",
                        if e.creator_type == rustudio_account::CreatorKind::User { "@" } else { "" },
                        e.creator_name,
                        e.id,
                        if e.updated.is_empty() { String::new() } else { format!("  ·  updated {}", date(&e.updated)) },
                        if e.team_create == Some(true) { "  ·  Team Create" } else { "" }
                    ))
                    .small()
                    .color(theme::text_dim()),
                );
            });
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let open = c.expanded.contains(&e.id);
                if ui.small_button(if open { "Hide places" } else { "Places" }).clicked() {
                    todo.push(PickerDo::Expand(e.id));
                }
                if let Some(root) = e.root_place_id {
                    if ui.small_button("Open").on_hover_text("Open the start place").clicked() {
                        todo.push(PickerDo::Open(root, None));
                    }
                }
            });
        });
        if c.expanded.contains(&e.id) {
            ui.indent(("places", e.id), |ui| match c.places.get(&e.id) {
                Some(Ok(ps)) if ps.is_empty() => {
                    ui.label(RichText::new("Loading places…").small().color(theme::text_dim()));
                }
                Some(Ok(ps)) => {
                    for p in ps {
                        ui.horizontal(|ui| {
                            ui.label(format!(
                                "{}{}  ({})",
                                if Some(p.id) == e.root_place_id { "★ " } else { "" },
                                p.name,
                                p.id
                            ));
                            if ui.small_button("Open").clicked() {
                                todo.push(PickerDo::Open(p.id, None));
                            }
                            if ui.small_button("Versions…").clicked() {
                                todo.push(PickerDo::Versions(p.id, p.name.clone()));
                            }
                        });
                    }
                }
                Some(Err(err)) => {
                    ui.label(RichText::new(err).small().color(theme::warn()));
                }
                None => {}
            });
        }
        ui.add_space(2.0);

        if !expanded {
            let h = ui.cursor().top() - top - ui.spacing().item_spacing.y;
            ui.data_mut(|d| d.insert_temp(h_id, h));
        }
    }

    if more {
        let probe = egui::Rect::from_min_size(ui.cursor().min, egui::vec2(ui.available_width(), row_h));
        ui.label(RichText::new("Loading more…").small().color(theme::text_dim()));
        if ui.is_rect_visible(probe) {
            todo.push(PickerDo::More(src));
        }
    }

    visible.retain(|u| !c.icons_asked.contains(u));

    if !visible.is_empty() {
        todo.push(PickerDo::Icons(visible));
    }
}

fn recent_list(ui: &mut egui::Ui, c: &CloudUi, todo: &mut Vec<PickerDo>) {
    let recent: Vec<RecentPlace> = c.cache.recent();
    if recent.is_empty() {
        ui.label(
            RichText::new("No places opened from Roblox yet. Open one from another tab, or by ID or URL below.")
                .color(theme::text_dim()),
        );
        return;
    }
    let missing: Vec<u64> = recent
        .iter()
        .map(|r| r.origin.universe_id)
        .filter(|u| !c.icons_asked.contains(u))
        .collect();
    if !missing.is_empty() {
        todo.push(PickerDo::Icons(missing));
    }
    for r in &recent {
        let o = &r.origin;
        let cached = c.cache.cached_versions(o.place_id);
        ui.horizontal(|ui| {
            icon(ui, c, o.universe_id);
            ui.vertical(|ui| {
                ui.label(RichText::new(&o.name).strong());
                ui.label(
                    RichText::new(format!(
                        "{} by {}  ·  place {}  ·  {}",
                        o.experience,
                        o.creator_label(),
                        o.place_id,
                        match cached.first() {
                            Some(v) => format!("version {v} cached"),
                            None => "not cached".into(),
                        }
                    ))
                    .small()
                    .color(theme::text_dim()),
                );
            });
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui.small_button("Remove").on_hover_text("Remove from Recent (the cached copy stays)").clicked() {
                    todo.push(PickerDo::Forget(o.place_id));
                }
                if ui.small_button("Versions…").clicked() {
                    todo.push(PickerDo::Versions(o.place_id, o.name.clone()));
                }
                if ui
                    .small_button("Open")
                    .on_hover_text("Download the latest version (the cached copy when Roblox can't be reached)")
                    .clicked()
                {
                    todo.push(PickerDo::Open(o.place_id, None));
                }
            });
        });
        ui.add_space(2.0);
    }
}

fn write_live_terrain(
    inst: &mut rbx_dom_weak::Instance,
    lods: &mut HashMap<[i32; 3], u8>,
    chunks: impl IntoIterator<Item = rustudio_net::replicator::TerrainChunk>,
) -> usize {
    use rustudio_core::terrain::Voxels;
    let property = rbx_dom_weak::ustr("SmoothGrid");
    // Start an authoritative grid on the first update, replacing a saved
    // fallback that arrived while the server stream was still pending.
    let mut grid = if lods.is_empty() {
        Voxels::empty()
    } else {
        match inst.properties.get(&property) {
            Some(rbx_types::Variant::BinaryString(bytes)) =>
                Voxels::decode(bytes.as_ref()).unwrap_or_else(|_| Voxels::empty()),
            _ => Voxels::empty(),
        }
    };
    let applied = apply_live_terrain(&mut grid, lods, chunks);
    if applied != 0 {
        inst.properties.insert(property, rbx_types::Variant::BinaryString(grid.encode().into()));
    }
    applied
}

/// Apply received terrain chunks. Live edits (mode 2), non-streaming packets
/// (`mode: None`), and empty clear chunks (e.g. `lod = 3, size_log2 = 1`
/// clears sent after carving/cleanup) always overwrite the box; streamed
/// non-empty chunks only overwrite if their LOD is at least as fine as the
/// last applied LOD for that origin.
fn apply_live_terrain(
    grid: &mut rustudio_core::terrain::Voxels,
    lods: &mut HashMap<[i32; 3], u8>,
    chunks: impl IntoIterator<Item = rustudio_net::replicator::TerrainChunk>,
) -> usize {
    use rustudio_core::terrain::{material_name, WATER};
    use rustudio_net::replicator::TerrainRun;

    let mut applied = 0;
    let cells = chunks.into_iter().flat_map(|mut chunk| {
        let authoritative = chunk.runs.is_empty() || matches!(chunk.mode, None | Some(2));
        let selected = (authoritative || lods.get(&chunk.origin).is_none_or(|lod| chunk.lod <= *lod))
            && chunk.runs.iter().all(|run| material_name(run.material) != "Unknown");
        if !selected {
            return Vec::new();
        }
        lods.insert(chunk.origin, chunk.lod);
        applied += 1;
        if chunk.runs.is_empty() {
            chunk.runs.push(TerrainRun {
                length: 1 << (3 * chunk.size_log2),
                material: 0,
                occupancy: 0,
                water: 0,
            });
        }
        let edge = 1 << chunk.size_log2;
        let scale = 1 << chunk.lod;
        let mut index = 0;
        let mut cells = Vec::with_capacity(4096);
        for run in chunk.runs {
            let water = if run.material > WATER && run.occupancy != 255 { run.water } else { 0 };
            for cell in index..index + i32::from(run.length) {
                let x = (cell % edge) * scale;
                let y = (cell / (edge * edge)) * scale;
                let z = (cell / edge % edge) * scale;
                for local in rustudio_core::terrain_region::each([x, y, z], [scale; 3]) {
                    if chunk.boxes.is_empty() || chunk.boxes.iter().any(|(offset, extent)| {
                        (0..3).all(|axis| {
                            let start = i32::from(offset[axis]);
                            (start..start + i32::from(extent[axis])).contains(&local[axis])
                        })
                    }) {
                        let position = std::array::from_fn(|axis| chunk.origin[axis] + local[axis]);
                        cells.push((position, (run.material, run.occupancy, water)));
                    }
                }
            }
            index += i32::from(run.length);
        }
        cells
    });
    grid.set_raw_many(cells);
    applied
}

/// Workspace.Terrain when it has no voxels yet (no SmoothGrid, or an empty one).
fn live_terrain_without_voxels(doc: &Document) -> Option<rbx_types::Ref> {
    let ws = doc.workspace()?;
    let terrain = doc.find_child(ws, "Terrain").filter(|t| doc.class_of(*t).is_some_and(|c| c == "Terrain"))?;
    let empty = match doc.prop(terrain, "SmoothGrid") {
        Some(rbx_types::Variant::BinaryString(b)) => {
            let b: &[u8] = b.as_ref();
            b.len() <= 2
        }
        None => true,
        _ => false,
    };
    empty.then_some(terrain)
}

/// True when the live Team Create DOM is missing Terrain/MaterialService
/// styling properties that are stored in the place file (MaterialColors,
/// GrassLength, Decoration, or MaterialService.Use2022Materials*).
fn live_missing_terrain_style(doc: &rustudio_core::doc::Document) -> bool {
    let missing_terrain = doc
        .workspace()
        .and_then(|ws| doc.find_child(ws, "Terrain"))
        .and_then(|t| doc.dom.get_by_ref(t))
        .is_some_and(|i| {
            !i.properties.contains_key(&rbx_dom_weak::ustr("MaterialColors"))
                || !i.properties.contains_key(&rbx_dom_weak::ustr("GrassLength"))
                || !i.properties.contains_key(&rbx_dom_weak::ustr("Decoration"))
        });
    let missing_2022 = doc
        .find_child(doc.dom.root_ref(), "MaterialService")
        .and_then(|ms| doc.dom.get_by_ref(ms))
        .is_some_and(|i| {
            !i.properties.contains_key(&rbx_dom_weak::ustr("Use2022Materials"))
                && !i.properties.contains_key(&rbx_dom_weak::ustr("Use2022MaterialsXml"))
        });
    missing_terrain || missing_2022
}

/// Terrain voxels and material/grass styling recovered from a place's saved
/// RBXL when the Team Create stream omits them.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct SavedPlaceTerrain {
    pub smooth_grid: Option<Vec<u8>>,
    pub material_colors: Option<Vec<u8>>,
    pub grass_length: Option<f32>,
    pub decoration: Option<bool>,
    pub use_2022_materials: Option<bool>,
}

impl SavedPlaceTerrain {
    fn is_empty(&self) -> bool {
        self.smooth_grid.is_none()
            && self.material_colors.is_none()
            && self.grass_length.is_none()
            && self.decoration.is_none()
            && self.use_2022_materials.is_none()
    }
}

/// Fetches the place's latest saved version on a worker and hands back its
/// Terrain voxels and material/grass styling properties.
fn saved_terrain(client: rustudio_core::assets::SharedClient, place: u64) -> Option<std::sync::mpsc::Receiver<SavedPlaceTerrain>> {
    let session = client.lock().ok()?.as_ref()?.session.downloader();
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::Builder::new()
        .name("tc-saved-terrain".into())
        .spawn(move || {
            let Ok(bytes) = session.download_asset(place, None) else { return };
            if let Some(saved) = saved_place_terrain_of_place(&bytes) {
                let _ = tx.send(saved);
            }
        })
        .ok()?;
    Some(rx)
}

/// Terrain voxels + MaterialColors/GrassLength/Decoration + MaterialService
/// Use2022Materials from a place file (binary or XML).
pub(crate) fn saved_place_terrain_of_place(bytes: &[u8]) -> Option<SavedPlaceTerrain> {
    let dom = if bytes.starts_with(b"<roblox!") {
        rbx_binary::from_reader(bytes).ok()?
    } else {
        rbx_xml::from_reader_default(bytes).ok()?
    };
    let mut out = SavedPlaceTerrain::default();
    if let Some(ws) = dom.root().children().iter().filter_map(|r| dom.get_by_ref(*r)).find(|i| i.class.as_str() == "Workspace") {
        if let Some(terrain) = ws.children().iter().filter_map(|r| dom.get_by_ref(*r)).find(|i| i.class.as_str() == "Terrain") {
            if let Some(grid) = terrain.properties.get(&rbx_dom_weak::ustr("SmoothGrid")).and_then(|v| match v {
                rbx_types::Variant::BinaryString(b) => { let s: &[u8] = b.as_ref(); Some(s.to_vec()) }
                rbx_types::Variant::SharedString(s) => Some(s.data().to_vec()),
                _ => None,
            }) {
                if grid.len() > 2 {
                    out.smooth_grid = Some(grid);
                }
            }
            out.material_colors = terrain
                .properties
                .get(&rbx_dom_weak::ustr("MaterialColors"))
                .and_then(rustudio_core::terrain_mat::material_colors_bytes);
            out.grass_length = terrain
                .properties
                .get(&rbx_dom_weak::ustr("GrassLength"))
                .and_then(|v| match v {
                    rbx_types::Variant::Float32(f) => Some(*f),
                    rbx_types::Variant::Float64(f) => Some(*f as f32),
                    _ => None,
                });
            out.decoration = terrain
                .properties
                .get(&rbx_dom_weak::ustr("Decoration"))
                .and_then(|v| match v {
                    rbx_types::Variant::Bool(b) => Some(*b),
                    _ => None,
                });
        }
    }
    if let Some(ms) = dom.root().children().iter().filter_map(|r| dom.get_by_ref(*r)).find(|i| i.class.as_str() == "MaterialService") {
        out.use_2022_materials = ["Use2022Materials", "Use2022MaterialsXml"].iter().find_map(|k| {
            match ms.properties.get(&rbx_dom_weak::ustr(k)) {
                Some(rbx_types::Variant::Bool(b)) => Some(*b),
                _ => None,
            }
        });
    }
    (!out.is_empty()).then_some(out)
}

/// Terrain.SmoothGrid of a place file (binary or XML), when it holds voxels.
#[cfg(test)]
pub(crate) fn smooth_grid_of_place(bytes: &[u8]) -> Option<Vec<u8>> {
    saved_place_terrain_of_place(bytes)?.smooth_grid
}

#[cfg(test)]
mod saved_terrain_tests {
    use rbx_dom_weak::{InstanceBuilder, WeakDom};

    fn place(grid: Option<Vec<u8>>) -> Vec<u8> {
        let mut dom = WeakDom::new(InstanceBuilder::new("DataModel"));
        let ws = dom.insert(dom.root_ref(), InstanceBuilder::new("Workspace").with_name("Workspace"));
        let mut t = InstanceBuilder::new("Terrain").with_name("Terrain");
        if let Some(g) = grid {
            t = t.with_property("SmoothGrid", rbx_types::BinaryString::from(g));
        }
        dom.insert(ws, t);
        let mut out = Vec::new();
        rbx_binary::to_writer(&mut out, &dom, &[ws]).unwrap();
        out
    }

    #[test]
    fn captured_live_terrain_update_replaces_loaded_voxels() {
        use rustudio_core::terrain::{material_index, Voxels};
        use rustudio_net::replicator::{Decoder, RepOp};

        // Same box before and after the unsaved edit in a scratch        // place. The two packets arrive after initial instances.
        let before = [
            0x8d, 0x01, 0x81, 0x2f, 0x00, 0x00, 0x03, 0x98, 0x00, 0x00, 0x00, 0x37, 0x01, 0x00,
            0x00, 0x28, 0xb5, 0x2f, 0xfd, 0x60, 0x37, 0x00, 0x75, 0x04, 0x00, 0xc2, 0x85, 0x13,
            0x1d, 0xb0, 0x25, 0xe9, 0x0c, 0x39, 0xe5, 0x29, 0x01, 0x0b, 0x4b, 0x4a, 0x8d, 0xc5,
            0x12, 0x15, 0x05, 0xd7, 0x1c, 0x72, 0x40, 0x52, 0x76, 0xdb, 0xad, 0x91, 0x46, 0x88,
            0x25, 0x3b, 0x95, 0x94, 0x90, 0xa4, 0x5e, 0xf0, 0xc3, 0x19, 0x0e, 0xa3, 0x30, 0x3a,
            0x81, 0x1f, 0x03, 0x43, 0xc7, 0xf4, 0x43, 0x9c, 0xe8, 0x86, 0xb8, 0x75, 0x83, 0x0b,
            0x50, 0xe9, 0xa8, 0x17, 0x79, 0xa0, 0xdb, 0xa5, 0xbc, 0x48, 0x21, 0x2f, 0x92, 0x2e,
            0x3f, 0xdd, 0x72, 0x40, 0xaf, 0xaa, 0x3a, 0x01, 0x1a, 0x00, 0x39, 0x39, 0x3a, 0xb9,
            0xe0, 0x32, 0x30, 0x2f, 0x45, 0x58, 0x53, 0x27, 0x41, 0xb5, 0x97, 0x32, 0xd9, 0x4e,
            0xd9, 0xd4, 0xb1, 0x22, 0x34, 0xc9, 0x4a, 0xdc, 0x51, 0x13, 0x41, 0x5d, 0x37, 0x35,
            0xf5, 0x18, 0x62, 0xba, 0x70, 0x07, 0xed, 0x45, 0x81, 0x8b, 0x29, 0x04, 0x34, 0x25,
            0x26, 0xaa, 0x05, 0x2f, 0x0d, 0x7f, 0xca, 0x9d, 0x79, 0xfe, 0xdb, 0xb2, 0x04,
        ];
        let after = [
            0x8d, 0x01, 0x81, 0x2f, 0x00, 0x00, 0x03, 0xb1, 0x00, 0x00, 0x00, 0xc7, 0x01, 0x00,
            0x00, 0x28, 0xb5, 0x2f, 0xfd, 0x60, 0xc7, 0x00, 0x3d, 0x05, 0x00, 0x02, 0x07, 0x17,
            0x1f, 0xb0, 0x25, 0xe9, 0x1c, 0x5c, 0xca, 0x53, 0x02, 0x0b, 0x65, 0x19, 0xa5, 0x2a,
            0x21, 0x4b, 0x42, 0x14, 0x1c, 0x72, 0x00, 0x32, 0x25, 0x29, 0xa4, 0xed, 0xd6, 0x08,
            0x21, 0xad, 0xb5, 0x1d, 0xa7, 0xb4, 0xb5, 0xb5, 0xb5, 0x35, 0x58, 0xc4, 0x0c, 0xaa,
            0x34, 0xd8, 0x11, 0x73, 0x58, 0x9d, 0xc8, 0x0d, 0xaa, 0x90, 0x20, 0x07, 0xd2, 0x51,
            0x9e, 0x08, 0x30, 0x1d, 0xa3, 0xab, 0xcc, 0x51, 0xc7, 0xcc, 0xb1, 0x1b, 0x79, 0x20,
            0x11, 0x3d, 0xf5, 0x83, 0x0d, 0xe8, 0xa8, 0x16, 0xbb, 0x0b, 0x81, 0xdd, 0x65, 0x29,
            0xf6, 0xe9, 0xc8, 0x2e, 0xfa, 0xdd, 0xdd, 0x09, 0x1f, 0x00, 0xed, 0x0c, 0x00, 0x16,
            0xdc, 0x4c, 0xee, 0x2e, 0x0d, 0x5c, 0xc0, 0x13, 0xbc, 0x28, 0xa0, 0x00, 0xc1, 0xc0,
            0xbc, 0x14, 0x61, 0x4d, 0x9d, 0x04, 0xd5, 0x5e, 0xca, 0x64, 0x3b, 0x65, 0x53, 0xc7,
            0x8a, 0xd0, 0x24, 0x2b, 0x71, 0x47, 0x4d, 0x04, 0x75, 0xdd, 0xd4, 0xd4, 0x63, 0x88,
            0xe9, 0xc2, 0x1d, 0xb4, 0x17, 0x05, 0x2e, 0xa6, 0x10, 0xd0, 0x94, 0x98, 0xa8, 0x16,
            0xbc, 0x34, 0xfc, 0x29, 0x77, 0xe6, 0xf9, 0x6f, 0xcb, 0x12,
        ];
        let mut dom = WeakDom::new(InstanceBuilder::new("DataModel"));
        let ws = dom.insert(dom.root_ref(), InstanceBuilder::new("Workspace"));
        let terrain = dom.insert(ws, InstanceBuilder::new("Terrain"));
        let mut decoder = Decoder::new();
        let mut lods = Default::default();
        for (frame, expected) in [
            (before.as_slice(), 0),
            (after.as_slice(), material_index("CrackedLava").unwrap()),
        ] {
            let mut ops = decoder.decode_frame(frame[0], &frame[1..]);
            assert!(decoder.errors.is_empty(), "{:?}", decoder.errors);
            let Some(RepOp::Terrain { id: 0x2f81, chunks }) = ops.pop() else {
                panic!("expected the captured Terrain update");
            };
            assert!(ops.is_empty());
            let inst = dom.get_by_ref_mut(terrain).unwrap();
            assert_eq!(super::write_live_terrain(inst, &mut lods, chunks), 1);
            let grid = Voxels::from_dom(&dom).expect("Terrain has a SmoothGrid").unwrap();
            assert_eq!(grid.get_raw([11, 9, 11]).0, expected);
            if expected != 0 {
                assert_eq!(grid.get_raw([11, 9, 11]), (expected, 255, 0));
            }
        }
    }

    #[test]
    fn smooth_grid_comes_from_the_saved_place() {
        let mut v = rustudio_core::terrain::Voxels::empty();
        let grass = rustudio_core::terrain::material_index("Grass").unwrap();
        v.fill([0.0, 0.0, 0.0], [16.0, 8.0, 16.0], grass, |_| 1.0);
        let grid = v.encode();
        assert_eq!(super::smooth_grid_of_place(&place(Some(grid.clone()))), Some(grid));
        assert_eq!(super::smooth_grid_of_place(&place(Some(vec![1, 5]))), None);
        assert_eq!(super::smooth_grid_of_place(&place(None)), None);
    }

    #[test]
    fn saved_place_terrain_recovers_material_colors_grass_and_2022() {
        let mut dom = WeakDom::new(InstanceBuilder::new("DataModel"));
        let ws = dom.insert(dom.root_ref(), InstanceBuilder::new("Workspace").with_name("Workspace"));
        let mut colors = vec![0u8; 69];
        colors[12..15].copy_from_slice(&[104, 113, 93]);
        let terrain = InstanceBuilder::new("Terrain")
            .with_name("Terrain")
            .with_property("MaterialColors", rbx_types::BinaryString::from(colors.clone()))
            .with_property("GrassLength", 0.3f32)
            .with_property("Decoration", true);
        dom.insert(ws, terrain);
        let ms = dom.insert(
            dom.root_ref(),
            InstanceBuilder::new("MaterialService")
                .with_name("MaterialService")
                .with_property("Use2022MaterialsXml", true),
        );
        let mut out = Vec::new();
        rbx_binary::to_writer(&mut out, &dom, &[ws, ms]).unwrap();
        let saved = super::saved_place_terrain_of_place(&out).expect("saved terrain style");
        assert_eq!(saved.material_colors, Some(colors));
        assert_eq!(saved.grass_length, Some(0.3));
        assert_eq!(saved.decoration, Some(true));
        assert_eq!(saved.use_2022_materials, Some(true));
    }

    #[test]
    fn studio_publish_and_save_output_lines() {
        use rustudio_account::VersionType as VT;
        assert_eq!(
            super::format_cloud_save_message(VT::Published, "Lobby", "MyGame", false, None),
            "Published new changes in \"Lobby\" to Roblox."
        );
        assert_eq!(
            super::format_cloud_save_message(VT::Saved, "Lobby", "MyGame", false, None),
            "Saved new changes in \"Lobby\" to Roblox."
        );
        assert_eq!(
            super::format_cloud_save_message(VT::Published, "MyGame", "MyGame", true, None),
            "Published \"MyGame\" to Roblox."
        );
        assert_eq!(
            super::format_cloud_save_message(VT::Published, "Lobby", "MyGame", true, None),
            "Published \"Lobby\" to \"MyGame\" in Roblox."
        );
        assert_eq!(
            super::format_cloud_save_message(VT::Saved, "MyGame", "MyGame", true, None),
            "Saved \"MyGame\" to Roblox."
        );
        assert_eq!(
            super::format_cloud_save_message(VT::Saved, "Lobby", "MyGame", true, None),
            "Saved \"Lobby\" to \"MyGame\" in Roblox."
        );
        assert_eq!(
            super::format_cloud_save_message(VT::Published, "Target", "Target", true, Some("Current")),
            "Published \"Target\" to Roblox, but you are still editing \"Current\"."
        );
        assert_eq!(
            super::format_cloud_save_message(VT::Published, "Target", "Game", true, Some("Current")),
            "Published \"Target\" to \"Game\" in Roblox, but you are still editing \"Current\"."
        );
        assert_eq!(
            super::format_cloud_save_message(VT::Saved, "Target", "Target", true, Some("Current")),
            "Saved \"Target\" to Roblox, but you are still editing \"Current\"."
        );
        assert_eq!(
            super::format_cloud_save_message(VT::Saved, "Target", "Game", true, Some("Current")),
            "Saved \"Target\" to \"Game\" in Roblox, but you are still editing \"Current\"."
        );
        assert_eq!(
            super::format_cloud_save_failed(VT::Published, "Lobby"),
            "Lobby publish failed."
        );
        assert_eq!(
            super::format_cloud_save_failed(VT::Saved, "Lobby"),
            "Lobby save failed."
        );
    }

    #[test]
    fn reconnect_backoff_grows_exponentially_to_16s() {
        assert_eq!(super::reconnect_backoff_secs(0), 1);
        assert_eq!(super::reconnect_backoff_secs(1), 2);
        assert_eq!(super::reconnect_backoff_secs(2), 4);
        assert_eq!(super::reconnect_backoff_secs(3), 8);
        assert_eq!(super::reconnect_backoff_secs(4), 16);
        assert_eq!(super::reconnect_backoff_secs(5), 16);
    }
}
