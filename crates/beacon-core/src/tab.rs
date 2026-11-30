use gosub_engine::tab::TabHandle;
use gosub_engine::tab::TabId as EngineTabId;
use gosub_engine::NavigationId;
use std::collections::{HashMap, VecDeque};
use std::fmt;
use std::fmt::Debug;
use std::str::FromStr;
use url::Url;
use uuid::Uuid;

pub use gosub_engine::tab::{HistoryEntryId, HistorySnapshot};

/// Session history lives in the engine (a tree: back = parent, forward = children); the shell
/// only mirrors the latest [`HistorySnapshot`] it was sent so the back/forward buttons and the
/// forward-branch menu can update without a round-trip. Empty until the first
/// `HistoryChanged` event arrives.
#[derive(Clone, Debug, Default)]
pub struct History {
    snapshot: Option<HistorySnapshot>,
}

impl History {
    pub fn update(&mut self, snapshot: HistorySnapshot) {
        self.snapshot = Some(snapshot);
    }

    /// The entry the tab is on: the page it shows, once one has committed.
    fn current_entry(&self) -> Option<&gosub_engine::tab::HistoryEntrySummary> {
        let snapshot = self.snapshot.as_ref()?;
        snapshot.entries.get(snapshot.current?.0)
    }

    pub fn can_go_back(&self) -> bool {
        self.snapshot.as_ref().is_some_and(|s| s.can_go_back)
    }

    pub fn can_go_forward(&self) -> bool {
        self.snapshot.as_ref().is_some_and(|s| !s.forward.is_empty())
    }

    /// Forward branches of the current entry (preferred first), as `(id, url)` pairs.
    pub fn forward_children(&self) -> Vec<(HistoryEntryId, Url)> {
        self.snapshot
            .as_ref()
            .map(|s| s.forward.iter().map(|e| (e.id, e.url.clone())).collect())
            .unwrap_or_default()
    }

    /// The whole tree as lines for a history view, top to bottom.
    ///
    /// Plain depth-first indentation would push every navigation one level deeper, so an
    /// ordinary run of twenty clicks would draw as a staircase twenty steps wide. Instead each
    /// entry has one child that *continues* its line at the same depth -- the one on the path
    /// to the current entry, or else the newest -- and only the others are indented, as side
    /// branches. Those come first, so the continuing line reads on below them: A, the
    /// branches abandoned at A, then where the user went from A in the end.
    pub fn tree(&self) -> Vec<HistoryTreeRow> {
        let Some(snapshot) = self.snapshot.as_ref() else {
            return Vec::new();
        };
        let entries = &snapshot.entries;

        // `entries` is in creation order with `index == id.0`, so children collected in one
        // pass are in creation order too. A parent that is not in the list makes its entry a
        // root rather than vanishing: the engine never sends one, but a view that drops pages
        // is worse than one that shows them unattached.
        let mut children: Vec<Vec<usize>> = vec![Vec::new(); entries.len()];
        let mut roots = Vec::new();
        for (index, entry) in entries.iter().enumerate() {
            match entry.parent.map(|p| p.0) {
                Some(parent) if parent < entries.len() && parent != index => children[parent].push(index),
                _ => roots.push(index),
            }
        }

        // The current entry and its ancestors. Bounded by the entry count, so a cycle in a
        // malformed snapshot ends the walk instead of the program.
        let mut on_path = vec![false; entries.len()];
        let mut cursor = snapshot.current.map(|c| c.0).filter(|&c| c < entries.len());
        for _ in 0..entries.len() {
            let Some(index) = cursor else { break };
            if on_path[index] {
                break;
            }
            on_path[index] = true;
            cursor = entries[index].parent.map(|p| p.0).filter(|&p| p < entries.len());
        }

        let next = snapshot.forward.first().map(|e| e.id);
        let mut rows = Vec::with_capacity(entries.len());
        // An explicit stack rather than recursion: a long linear history is a chain as deep
        // as it is long, and every link of it continues at the same depth.
        let mut stack: Vec<(usize, usize)> = roots.iter().rev().map(|&r| (r, 0)).collect();
        let mut seen = vec![false; entries.len()];
        while let Some((index, depth)) = stack.pop() {
            if std::mem::replace(&mut seen[index], true) {
                continue;
            }
            let entry = &entries[index];
            rows.push(HistoryTreeRow {
                id: entry.id,
                depth,
                url: entry.url.clone(),
                title: entry.title.clone(),
                current: snapshot.current == Some(entry.id),
                on_current_path: on_path[index],
                next: next == Some(entry.id),
            });

            let kids = &children[index];
            let Some(main) = kids.iter().copied().find(|&k| on_path[k]).or_else(|| kids.last().copied()) else {
                continue;
            };
            // Pushed in reverse of reading order: the continuing line last, below the side
            // branches, which pop in creation order.
            stack.push((main, depth));
            for &side in kids.iter().rev().filter(|&&k| k != main) {
                stack.push((side, depth + 1));
            }
        }
        rows
    }
}

/// One line of the history view: an entry and where it sits in the drawing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HistoryTreeRow {
    pub id: HistoryEntryId,
    /// How many side branches deep the entry is; the main line is 0.
    pub depth: usize,
    pub url: Url,
    pub title: Option<String>,
    /// The entry the tab is showing.
    pub current: bool,
    /// The current entry or one of its ancestors: what "back" walks through.
    pub on_current_path: bool,
    /// Where a plain "forward" would go.
    pub next: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Copy)]
pub struct TabId(Uuid);

impl Default for TabId {
    fn default() -> Self {
        Self::new()
    }
}

impl TabId {
    pub fn new() -> Self {
        TabId(Uuid::new_v4())
    }

    pub fn from_uuid(uuid: Uuid) -> Self {
        TabId(uuid)
    }
}

impl FromStr for TabId {
    type Err = uuid::Error;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Uuid::parse_str(s).map(TabId)
    }
}

// Optional: Implement `Display` for easier printing
impl fmt::Display for TabId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

#[derive(Clone)]
pub struct GosubTab {
    /// Tab is currently loading
    loading: bool,
    /// Id of the tab
    id: TabId,
    /// Tab is pinned and cannot be moved from the leftmost position
    pinned: bool,
    /// Tab content is private and not saved in history
    private: bool,
    /// URL that is loaded into the tab
    url: Url,
    /// Mirror of the engine's session history for this tab (back/forward state)
    history: History,
    /// Panic message when the engine worker for this tab crashed.
    crashed: Option<String>,
    /// The tab shows the error page (see `showing_error`).
    showing_error: bool,
    /// What was typed when it is no URL at all (see `typed_address`).
    typed_address: Option<String>,
    /// Title of the tab
    title: String,
    /// The tab's favicon, exactly as the engine fetched it: an encoded image, usually
    /// PNG or ICO. Decoding needs a toolkit, so it is left to whichever frontend is
    /// drawing the tab strip.
    favicon: Option<Vec<u8>>,
    /// The favicon of the page the tab shows, while a load runs that may end without a page.
    favicon_before_load: Option<Vec<u8>>,
    /// Actual content (HTML) of the tab
    content: String,
    /// Handle to the engine-side tab that drives navigation and rendering.
    tab_handle: Option<TabHandle>,
    /// The history the tab was restored with, for the session until the engine has it (see
    /// `session::tab_history`).
    saved_history: Option<gosub_engine::tab::History>,
    /// The navigation the engine started last (see `is_latest_navigation`).
    navigation: Option<NavigationId>,
}

impl Debug for GosubTab {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("GosubTab")
            .field("id", &self.id)
            .field("title", &self.title)
            .finish()
    }
}

impl GosubTab {
    pub fn new(url: Url, title: &str) -> Self {
        GosubTab {
            loading: false,
            id: TabId::new(),
            pinned: false,
            private: false,
            url,
            history: History::default(),
            crashed: None,
            showing_error: false,
            typed_address: None,
            title: title.to_string(),
            favicon: None,
            favicon_before_load: None,
            content: String::new(),
            tab_handle: None,
            saved_history: None,
            navigation: None,
        }
    }

    /// Returns the engine tab handle, if one has been attached.
    pub fn tab_handle(&self) -> Option<TabHandle> {
        self.tab_handle.clone()
    }

    /// Returns the engine-side tab id, if a handle has been attached.
    pub fn engine_tab_id(&self) -> Option<EngineTabId> {
        self.tab_handle.as_ref().map(|h| h.tab_id)
    }

    /// Returns true once this tab is backed by an engine tab.
    pub fn has_engine_tab(&self) -> bool {
        self.tab_handle.is_some()
    }

    /// Attach the engine tab. A new one starts its own history, so a history restored into
    /// the one before no longer stands for this tab.
    pub fn set_tab_handle(&mut self, handle: TabHandle) {
        self.tab_handle = Some(handle);
        self.saved_history = None;
    }

    /// The history this tab's engine tab was restored with, if it was. Set after
    /// [`Self::set_tab_handle`].
    pub fn saved_history(&self) -> Option<&gosub_engine::tab::History> {
        self.saved_history.as_ref()
    }

    pub fn set_saved_history(&mut self, history: Option<gosub_engine::tab::History>) {
        self.saved_history = history;
    }

    /// Panic message when the tab's engine worker crashed; `None` while healthy.
    /// A crashed tab keeps its (dead) handle until `set_crashed(None)` after a revive.
    pub fn crashed(&self) -> Option<&str> {
        self.crashed.as_deref()
    }

    pub fn set_crashed(&mut self, error: Option<String>) {
        self.crashed = error;
    }

    /// Whether the tab shows the page a failed navigation gets
    /// (`error_page`): where a space press starts the game instead of
    /// reaching the page.
    pub fn showing_error(&self) -> bool {
        self.showing_error
    }

    pub fn set_showing_error(&mut self, showing: bool) {
        self.showing_error = showing;
    }

    /// An address typed into the bar that does not parse. The tab shows the error page for
    /// it under some stand-in URL; the address bar shows this instead, and a reload retries it.
    pub fn typed_address(&self) -> Option<&str> {
        self.typed_address.as_deref()
    }

    pub fn set_typed_address(&mut self, address: Option<String>) {
        self.typed_address = address;
    }

    pub fn is_loading(&self) -> bool {
        self.loading
    }

    pub fn set_loading(&mut self, loading: bool) {
        self.loading = loading;
    }

    pub fn set_navigation(&mut self, nav_id: NavigationId) {
        self.navigation = Some(nav_id);
    }

    /// Whether `nav_id` is the navigation the engine started last (or no start was seen).
    /// A newer navigation replaced can still report its end; that end is not the tab's.
    pub fn is_latest_navigation(&self, nav_id: NavigationId) -> bool {
        self.navigation.is_none_or(|latest| latest == nav_id)
    }

    pub fn id(&self) -> TabId {
        self.id
    }

    pub fn url(&self) -> &Url {
        &self.url
    }

    pub fn title(&self) -> &str {
        &self.title
    }

    pub fn set_pinned(&mut self, pinned: bool) {
        self.pinned = pinned;
    }

    pub fn is_pinned(&self) -> bool {
        self.pinned
    }

    pub fn set_private(&mut self, private: bool) {
        self.private = private;
    }

    pub fn set_content(&mut self, content: &str) {
        self.content = content.to_string();
    }

    pub fn content(&self) -> &str {
        &self.content
    }

    /// Moving to another URL drops the typed address: it belonged to the page before.
    pub fn set_url(&mut self, url: Url) {
        if url != self.url {
            self.typed_address = None;
        }
        self.url = url
    }

    pub fn history(&self) -> &History {
        &self.history
    }

    pub fn history_mut(&mut self) -> &mut History {
        &mut self.history
    }

    /// Back to the page the tab shows, after a load that ended without a new one (a 204, a
    /// download offer) left the address and title the shell gave the tab when it began, and no
    /// favicon: the shell cleared it, and the page's comes back.
    /// The address and the title, each when it changed: a load of the same address (a form
    /// posting to its own page) still retitled the tab.
    pub fn return_to_current_entry(&mut self) -> (Option<Url>, Option<String>) {
        self.restore_favicon_before_load();
        let Some(entry) = self.history.current_entry().cloned() else {
            return (None, None);
        };
        let title = entry.title.filter(|t| !t.trim().is_empty());
        let title = title.unwrap_or_else(|| entry.url.to_string());
        let url = (entry.url != self.url).then(|| {
            self.set_url(entry.url.clone());
            entry.url
        });
        let title = (title != self.title).then(|| {
            self.set_title(&title);
            title
        });
        (url, title)
    }

    pub fn set_title(&mut self, title: &str) {
        self.title = title.to_string();
    }

    pub fn favicon(&self) -> Option<&[u8]> {
        self.favicon.as_deref()
    }

    pub fn set_favicon(&mut self, favicon: Option<Vec<u8>>) {
        self.favicon = favicon;
    }

    /// A load begins: no favicon until the new page sends its own. The page's is kept for a
    /// load that ends without a page (see `return_to_current_entry`).
    pub fn clear_favicon_for_load(&mut self) {
        if let Some(favicon) = self.favicon.take() {
            self.favicon_before_load = Some(favicon);
        }
    }

    /// The load ended and the page stays (a 204, Stop): it gets its favicon back.
    pub fn restore_favicon_before_load(&mut self) {
        if let Some(favicon) = self.favicon_before_load.take() {
            self.favicon.get_or_insert(favicon);
        }
    }

    /// The load ended with a page of its own, or an error page: the old favicon is done with.
    pub fn forget_favicon_before_load(&mut self) {
        self.favicon_before_load = None;
    }
}

#[derive(Debug)]
pub enum TabCommand {
    Close(TabId), // Close index
    #[allow(dead_code)]
    CloseAll, // Close all
    Move(TabId, u32), // tab has been moved to given position
    Update(TabId), // Update tab (tab + content)
    Insert(TabId, u32), // Insert new tab at given position
    Activate(TabId), // Set as active
}

pub struct GosubTabManager {
    // All known tabs in the system
    tabs: HashMap<TabId, GosubTab>,
    // Actual ordering of the pinned tabs in the notebook.
    pinned_tab_order: VecDeque<TabId>,
    // Actual ordering of the ubpinned tabs in the notebook.
    unpinned_tab_order: VecDeque<TabId>,
    // list of commands to execute on the next tab notebook update
    commands: Vec<TabCommand>,
    // The tab the user is looking at. This used to live only in the widget tree (the GTK
    // stack's visible child), which meant nothing below the frontend could answer "is this
    // the active tab?" -- and most of the engine-event handling turns on exactly that.
    active: Option<TabId>,
}

impl Default for GosubTabManager {
    fn default() -> Self {
        Self::new()
    }
}

impl GosubTabManager {
    pub fn new() -> Self {
        GosubTabManager {
            tabs: HashMap::new(),
            unpinned_tab_order: VecDeque::new(),
            pinned_tab_order: VecDeque::new(),
            commands: Vec::new(),
            active: None,
        }
    }

    #[allow(dead_code)]
    pub fn get_by_tab(&self, tab_id: TabId) -> Option<&GosubTab> {
        self.tabs.get(&tab_id)
    }

    pub fn commands(&mut self) -> Vec<TabCommand> {
        std::mem::take(&mut self.commands)
    }

    pub fn tab_count(&self) -> usize {
        self.tabs.len()
    }

    /// Returns true when the given tab is the leftmost unpinned tab
    pub fn is_most_left_unpinned_tab(&self, tab_id: TabId) -> bool {
        self.unpinned_tab_order.front() == Some(&tab_id)
    }

    /// Returns true when the given tab is the rightmost tab
    pub fn is_most_right_tab(&self, tab_id: TabId) -> bool {
        self.unpinned_tab_order.back() == Some(&tab_id)
    }

    /// Ask for `tab_id` to become active. Records it and queues the command that makes
    /// the frontend switch to it.
    pub fn set_active(&mut self, tab_id: TabId) {
        self.active = Some(tab_id);
        self.commands.push(TabCommand::Activate(tab_id));
    }

    /// Record that `tab_id` *is* now active, without asking for it to be switched to.
    ///
    /// The frontend calls this once it has actually shown the tab. It must not go through
    /// [`Self::set_active`]: that queues `TabCommand::Activate`, which the frontend replays
    /// by switching tabs again, which would record it again -- a loop.
    pub fn mark_active(&mut self, tab_id: TabId) {
        self.active = Some(tab_id);
    }

    /// The tab the user is looking at, if any.
    pub fn active(&self) -> Option<TabId> {
        self.active
    }

    pub fn notify_tab_changed(&mut self, tab_id: TabId) {
        self.commands.push(TabCommand::Update(tab_id));
    }

    pub fn update_tab(&mut self, tab_id: TabId, tab: &GosubTab) {
        self.tabs.insert(tab_id, tab.clone());
        self.notify_tab_changed(tab_id);
    }

    pub fn pin_tab(&mut self, tab_id: TabId) {
        let tab = self.tabs.get_mut(&tab_id).unwrap();
        tab.set_pinned(true);

        self.unpinned_tab_order.retain(|id| id != &tab_id);
        self.pinned_tab_order.push_back(tab_id);

        // Tab has been moved to end of pinned tabs
        self.commands.push(TabCommand::Update(tab_id));
        self.commands
            .push(TabCommand::Move(tab_id, (self.pinned_tab_order.len() - 1) as u32));
    }

    pub fn unpin_tab(&mut self, tab_id: TabId) {
        let tab = self.tabs.get_mut(&tab_id).unwrap();
        tab.set_pinned(false);

        self.pinned_tab_order.retain(|id| id != &tab_id);
        self.unpinned_tab_order.push_front(tab_id);

        // Tab has been moved to begin of unpinned tabs
        self.commands.push(TabCommand::Update(tab_id));
        self.commands.push(TabCommand::Move(tab_id, self.pinned_tab_order.len() as u32));
    }

    /// Add `tab`, optionally at `position` — an index into the **visible strip** (see
    /// [`Self::order`]), which is what callers derive from the tab bar and what the view
    /// expects back on `TabCommand::Insert`. `None` appends.
    ///
    /// Pinned tabs occupy the front of the strip, so a pinned tab always lands among the
    /// pinned and an unpinned one among the unpinned; a strip index pointing into the other
    /// run is clamped to the nearest valid slot rather than crossing the boundary.
    ///
    /// The per-list index must not escape this function. It used to: the emitted position was
    /// an index into `unpinned_tab_order` while the view applied it to the whole strip, so with
    /// any pinned tab a new tab landed `pinned_len` slots too far left — and the incoming
    /// `position`, already a strip index, was inserted into the list as if it were a local one.
    pub fn add_tab(&mut self, tab: GosubTab, position: Option<usize>) -> TabId {
        let tab_id = tab.id();
        let pinned = tab.is_pinned();
        let pinned_len = self.pinned_tab_order.len();

        // Strip index -> index within the list this tab belongs to.
        let target = match position {
            None => usize::MAX, // append
            Some(strip) if pinned => strip.min(pinned_len),
            Some(strip) => strip.saturating_sub(pinned_len).min(self.unpinned_tab_order.len()),
        };

        let list = if pinned {
            &mut self.pinned_tab_order
        } else {
            &mut self.unpinned_tab_order
        };
        let local = if target > list.len() {
            list.push_back(tab_id);
            list.len() - 1
        } else {
            list.insert(target, tab_id);
            target
        };

        // Report the resting place as a strip index, matching what the view consumes.
        let global = if pinned { local } else { pinned_len + local };
        self.commands.push(TabCommand::Insert(tab_id, global as u32));

        // The first tab is active by definition -- nothing else can be, and the frontend
        // never has to switch to it, so nothing else would ever say so. Without this a
        // single-tab window has no active tab at all, and everything keyed on "is this the
        // active tab?" (the address bar, load progress, hover) silently does nothing.
        if self.active.is_none() {
            self.active = Some(tab_id);
        }

        self.tabs.insert(tab_id, tab);

        tab_id
    }

    /// The tab that should take focus once the tab at `index` has been removed from `order`:
    /// the one before it, or else whichever shifted into its place.
    fn neighbour_of(order: &VecDeque<TabId>, index: usize) -> Option<TabId> {
        if index == 0 {
            order.front().copied()
        } else {
            order.get(index - 1).copied()
        }
    }

    pub fn remove_tab(&mut self, tab_id: TabId) {
        // A tab lives in exactly one of the two order lists. Pinned tabs used to be skipped
        // here entirely - only `unpinned_tab_order` was consulted - so closing one dropped it
        // from `self.tabs` without ever emitting `TabCommand::Close`, leaving its chip and its
        // stack page orphaned in the UI.
        let from_pinned = self.pinned_tab_order.iter().position(|id| id == &tab_id);
        let from_unpinned = self.unpinned_tab_order.iter().position(|id| id == &tab_id);

        let next_active = match (from_pinned, from_unpinned) {
            (Some(index), _) => {
                self.pinned_tab_order.remove(index);
                Self::neighbour_of(&self.pinned_tab_order, index).or_else(|| self.unpinned_tab_order.front().copied())
            }
            (None, Some(index)) => {
                self.unpinned_tab_order.remove(index);
                Self::neighbour_of(&self.unpinned_tab_order, index).or_else(|| self.pinned_tab_order.back().copied())
            }
            // In neither order list: there is no chip or page to tear down.
            (None, None) => {
                self.tabs.remove(&tab_id);
                if self.active == Some(tab_id) {
                    self.active = None;
                }
                return;
            }
        };

        self.commands.push(TabCommand::Close(tab_id));
        match next_active {
            Some(new_active_tab) => self.set_active(new_active_tab),
            // Nothing left to hand over to; without this `active` would name a closed tab.
            None if self.active == Some(tab_id) => self.active = None,
            None => {}
        }

        self.tabs.remove(&tab_id);
    }

    pub fn get_tab(&self, tab_id: TabId) -> Option<GosubTab> {
        if let Some(tab) = self.tabs.get(&tab_id) {
            return Some(tab.clone());
        }
        None
    }

    pub fn order(&self) -> Vec<TabId> {
        let mut order = Vec::with_capacity(self.pinned_tab_order.len() + self.unpinned_tab_order.len());
        order.extend_from_slice(&self.pinned_tab_order.iter().cloned().collect::<Vec<TabId>>());
        order.extend_from_slice(&self.unpinned_tab_order.iter().cloned().collect::<Vec<TabId>>());

        order
    }

    /// The tabs that "Close Tabs to Left" should close: every unpinned tab sitting before
    /// `tab_id` in the visible order. Pinned tabs are always leftmost (see `order`), so they
    /// are skipped rather than closed.
    pub fn closable_tabs_left_of(&self, tab_id: TabId) -> Vec<TabId> {
        let mut tabs_to_close = Vec::new();

        for id in self.order() {
            // Our tab is found, so everything after it is to the right.
            if id == tab_id {
                break;
            }
            // Pinned tab, we cannot close it.
            match self.tabs.get(&id) {
                Some(tab) if !tab.is_pinned() => tabs_to_close.push(id),
                _ => continue,
            }
        }

        tabs_to_close
    }

    /// Move `tab_id` to `position`, an index into the visible strip order (see [`Self::order`]).
    ///
    /// Reordering never moves a tab across the pinned boundary: pinned tabs reorder among the
    /// pinned, unpinned among the unpinned, and a target past either end clamps to the nearest
    /// slot in the tab's own list. List membership changes only via [`Self::pin_tab`] /
    /// [`Self::unpin_tab`], so `is_pinned` and membership can never disagree.
    pub fn reorder(&mut self, tab_id: TabId, position: usize) {
        let Some((pinned, from, local_target)) = self.reorder_slots(tab_id, position) else {
            return;
        };
        if local_target == from {
            return;
        }

        let pinned_len = self.pinned_tab_order.len();
        let list = if pinned {
            &mut self.pinned_tab_order
        } else {
            &mut self.unpinned_tab_order
        };
        list.remove(from);
        list.insert(local_target, tab_id);

        // Report the resting place as a strip index, matching what the view expects.
        let global = if pinned { local_target } else { pinned_len + local_target };
        self.commands.push(TabCommand::Move(tab_id, global as u32));
    }

    /// For [`Self::reorder`]: whether `tab_id` is pinned, and its index in its own list now and
    /// after the move. `None` for a tab that is not in the strip.
    fn reorder_slots(&self, tab_id: TabId, position: usize) -> Option<(bool, usize, usize)> {
        // Unknown tab: nothing to reorder. This used to `.unwrap()`, which panics on a stale
        // id - the same failure that aborted the app from the Insert/Update handlers, since a
        // command batch can name a tab that an earlier command in the batch already closed.
        let pinned = self.tabs.get(&tab_id)?.is_pinned();
        let pinned_len = self.pinned_tab_order.len();

        let list = if pinned { &self.pinned_tab_order } else { &self.unpinned_tab_order };
        // `is_pinned` disagrees with list membership only if something set the flag directly
        // instead of going through pin_tab/unpin_tab.
        let from = list.iter().position(|id| id == &tab_id)?;

        // `position` indexes the concatenated strip (pinned first, then unpinned), which is what
        // the view resolves TabCommand::Move against. Translate it into this list, clamping
        // rather than letting a drag past the boundary change the tab's pinned state.
        let local_target = if pinned {
            position.min(list.len() - 1)
        } else {
            position.saturating_sub(pinned_len).min(list.len() - 1)
        };
        Some((pinned, from, local_target))
    }

    /// Move `tab_id` next to `target`: before it, or after it when `after` is set. This is a
    /// tab dropped on the left or right half of another tab's chip. Like [`Self::reorder`], it
    /// never crosses the pinned boundary.
    pub fn move_beside(&mut self, tab_id: TabId, target: TabId, after: bool) {
        if let Some(position) = self.beside_position(tab_id, target, after) {
            self.reorder(tab_id, position);
        }
    }

    /// Where [`Self::move_beside`] would put `tab_id`, as the tab it ends up next to and whether
    /// it lands after that tab. `None` when the tab would stay where it is. A drop across the
    /// pinned boundary names the tab at the boundary, not `target`, since that is where it lands.
    pub fn landing_beside(&self, tab_id: TabId, target: TabId, after: bool) -> Option<(TabId, bool)> {
        let position = self.beside_position(tab_id, target, after)?;
        let (pinned, from, local_target) = self.reorder_slots(tab_id, position)?;
        if local_target == from {
            return None;
        }

        let mut list: Vec<TabId> = if pinned {
            self.pinned_tab_order.iter().copied().collect()
        } else {
            self.unpinned_tab_order.iter().copied().collect()
        };
        list.remove(from);
        // A move happened, so the list holds at least one other tab.
        Some(match local_target {
            0 => (list[0], false),
            n => (list[n - 1], true),
        })
    }

    /// The strip index [`Self::reorder`] takes for a drop beside `target`.
    fn beside_position(&self, tab_id: TabId, target: TabId, after: bool) -> Option<usize> {
        let order = self.order();
        let from = order.iter().position(|id| *id == tab_id)?;
        let to = order.iter().position(|id| *id == target)?;
        if from == to {
            return None;
        }

        // `reorder` takes the index the tab ends up at, so count the target's slot as if the
        // tab had already been taken out of the strip.
        let to = if from < to { to - 1 } else { to };
        Some(to + usize::from(after))
    }

    /// Why `tab_id` may not be closed, or `None` when it may. The last tab never closes, and a
    /// pinned tab has to be unpinned first.
    pub fn close_refusal(&self, tab_id: TabId) -> Option<CloseRefusal> {
        if self.tab_count() == 1 {
            return Some(CloseRefusal::LastTab);
        }
        match self.tabs.get(&tab_id) {
            Some(tab) if tab.is_pinned() => Some(CloseRefusal::Pinned),
            _ => None,
        }
    }
}

/// See [`GosubTabManager::close_refusal`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CloseRefusal {
    LastTab,
    Pinned,
}

#[cfg(test)]
mod test {
    use super::{CloseRefusal, GosubTab, GosubTabManager, History, HistoryEntryId, HistorySnapshot, TabCommand, TabId};
    use gosub_engine::tab::HistoryEntrySummary;
    use gosub_engine::NavigationId;
    use url::Url;

    /// A history whose entries are `(name, parent)` in creation order, with `current` showing
    /// and `forward` as the engine would list it for that entry.
    fn history(entries: &[(&str, Option<usize>)], current: usize, forward: &[usize]) -> History {
        let summary = |index: usize| {
            let (name, parent) = entries[index];
            HistoryEntrySummary {
                id: HistoryEntryId(index),
                url: Url::parse(&format!("https://{name}.test/")).unwrap(),
                title: Some(name.to_string()),
                parent: parent.map(HistoryEntryId),
            }
        };
        let mut history = History::default();
        history.update(HistorySnapshot {
            current: Some(HistoryEntryId(current)),
            can_go_back: entries[current].1.is_some(),
            forward: forward.iter().map(|&i| summary(i)).collect(),
            entries: (0..entries.len()).map(summary).collect(),
        });
        history
    }

    /// `(title, depth)` per line, which is the shape of the drawing.
    fn shape(history: &History) -> Vec<(String, usize)> {
        history.tree().into_iter().map(|row| (row.title.unwrap(), row.depth)).collect()
    }

    #[test]
    fn a_load_that_ends_in_place_takes_the_tab_back_to_its_page() {
        let mut tab = GosubTab::new(Url::parse("https://b.test/").unwrap(), "b");
        tab.history = history(&[("a", None), ("b", Some(0))], 1, &[]);
        // What the shell does when the user asks for another address.
        let gone = Url::parse("https://b.test/status/204").unwrap();
        tab.set_url(gone.clone());
        tab.set_title(gone.as_str());

        let back = tab.return_to_current_entry();
        assert_eq!(back, (Some(Url::parse("https://b.test/").unwrap()), Some("b".to_string())));
        assert_eq!(tab.url().as_str(), "https://b.test/");
        assert_eq!(tab.title(), "b");
        // Already there: nothing to tell the shell.
        assert_eq!(tab.return_to_current_entry(), (None, None));

        // A form posting to its own page: same address, but the shell retitled the tab.
        tab.set_title("https://b.test/");
        assert_eq!(tab.return_to_current_entry(), (None, Some("b".to_string())));
        assert_eq!(tab.title(), "b");
    }

    #[test]
    fn a_load_that_ends_in_place_gives_the_page_its_favicon_back() {
        let mut tab = GosubTab::new(Url::parse("https://b.test/").unwrap(), "b");
        tab.history = history(&[("a", None), ("b", Some(0))], 1, &[]);
        tab.set_favicon(Some(vec![1, 2, 3]));
        tab.clear_favicon_for_load();
        assert_eq!(tab.favicon(), None);
        // A second load before the first ended keeps the page's, not the empty one.
        tab.clear_favicon_for_load();
        tab.return_to_current_entry();
        assert_eq!(tab.favicon(), Some(&[1u8, 2, 3][..]));

        // A load that got a page: its favicon, or none, stays.
        tab.clear_favicon_for_load();
        tab.forget_favicon_before_load();
        tab.return_to_current_entry();
        assert_eq!(tab.favicon(), None);
    }

    #[test]
    fn only_the_latest_navigation_is_the_tabs() {
        let mut tab = GosubTab::new(Url::parse("https://b.test/").unwrap(), "b");
        let (old, new) = (NavigationId::new(), NavigationId::new());
        assert!(tab.is_latest_navigation(old), "no start seen yet");
        tab.set_navigation(old);
        tab.set_navigation(new);
        assert!(!tab.is_latest_navigation(old));
        assert!(tab.is_latest_navigation(new));
    }

    #[test]
    fn a_typed_address_lasts_until_the_tab_moves_on() {
        let blank = Url::parse("about:blank").unwrap();
        let mut tab = GosubTab::new(blank.clone(), "New Tab");
        tab.set_typed_address(Some("http://exa mple.com".into()));

        // The engine committing the stand-in URL is not a move.
        tab.set_url(blank);
        assert_eq!(tab.typed_address(), Some("http://exa mple.com"));

        tab.set_url(Url::parse("https://example.com/").unwrap());
        assert_eq!(tab.typed_address(), None);
    }

    #[test]
    fn history_tree_is_empty_before_the_first_snapshot() {
        assert!(History::default().tree().is_empty());
    }

    #[test]
    fn a_straight_history_stays_on_one_line() {
        let h = history(&[("a", None), ("b", Some(0)), ("c", Some(1))], 2, &[]);
        assert_eq!(shape(&h), [("a".into(), 0), ("b".into(), 0), ("c".into(), 0)]);
    }

    /// Visit A, B, back, C, back, D: three branches under A, the user on D.
    #[test]
    fn abandoned_branches_indent_under_where_they_left() {
        let h = history(&[("a", None), ("b", Some(0)), ("c", Some(0)), ("d", Some(0))], 3, &[]);
        assert_eq!(shape(&h), [("a".into(), 0), ("b".into(), 1), ("c".into(), 1), ("d".into(), 0)]);

        let rows = h.tree();
        let current: Vec<_> = rows.iter().filter(|r| r.current).map(|r| r.id).collect();
        assert_eq!(current, [HistoryEntryId(3)]);
        let path: Vec<_> = rows.iter().filter(|r| r.on_current_path).map(|r| r.id).collect();
        assert_eq!(path, [HistoryEntryId(0), HistoryEntryId(3)]);
    }

    /// Back on A, the newest branch continues the line and the next "forward" is marked.
    #[test]
    fn at_a_fork_the_newest_branch_continues_and_forward_is_marked() {
        let h = history(&[("a", None), ("b", Some(0)), ("c", Some(0))], 0, &[2, 1]);
        assert_eq!(shape(&h), [("a".into(), 0), ("b".into(), 1), ("c".into(), 0)]);
        let next: Vec<_> = h.tree().iter().filter(|r| r.next).map(|r| r.id).collect();
        assert_eq!(next, [HistoryEntryId(2)]);
    }

    /// Jumped back into an old branch: that branch becomes the line, its subtree with it.
    #[test]
    fn the_current_path_is_the_line_even_through_an_old_branch() {
        let h = history(&[("a", None), ("b", Some(0)), ("b2", Some(1)), ("c", Some(0))], 2, &[]);
        assert_eq!(shape(&h), [("a".into(), 0), ("c".into(), 1), ("b".into(), 0), ("b2".into(), 0)]);
    }

    #[test]
    fn test_tab_id() {
        use std::str::FromStr;

        let id = TabId::new();
        let id_str = id.to_string();
        let id_parsed = TabId::from_str(&id_str).unwrap();

        assert_eq!(id, id_parsed);
    }

    #[test]
    fn test_tab_manager() {
        let mut manager = GosubTabManager::new();
        let tab = GosubTab::new(Url::parse("about:blank").unwrap(), "New tab");
        let tab_id = manager.add_tab(tab, None);

        assert_eq!(manager.tab_count(), 1);
        assert_eq!(manager.get_tab(tab_id).unwrap().url().as_str(), "about:blank");
        assert_eq!(manager.get_tab(tab_id).unwrap().title(), "New tab");

        manager.remove_tab(tab_id);
        assert_eq!(manager.tab_count(), 0);
    }

    #[test]
    fn test_tab_manager_remove() {
        let mut manager = GosubTabManager::new();
        let tab1 = GosubTab::new(Url::parse("about:blank").unwrap(), "New tab 1");
        let tab2 = GosubTab::new(Url::parse("about:blank").unwrap(), "New tab 2");
        let tab3 = GosubTab::new(Url::parse("about:blank").unwrap(), "New tab 3");

        let tab1_id = manager.add_tab(tab1, None);
        let tab2_id = manager.add_tab(tab2, None);
        let tab3_id = manager.add_tab(tab3, None);

        assert_eq!(manager.tab_count(), 3);

        manager.remove_tab(tab2_id);
        assert_eq!(manager.tab_count(), 2);
        assert_eq!(manager.order(), vec![tab1_id, tab3_id]);
    }

    /// Regression: closing a PINNED tab must emit `TabCommand::Close` and leave the order
    /// lists consistent. It used to be dropped from `tabs` with no command at all, so the UI
    /// kept its chip and its stack page forever.
    #[test]
    fn removing_a_pinned_tab_emits_close() {
        let mut manager = GosubTabManager::new();
        let mut pinned = GosubTab::new(Url::parse("about:blank").unwrap(), "pinned");
        pinned.set_pinned(true);
        let plain = GosubTab::new(Url::parse("about:blank").unwrap(), "plain");

        let pinned_id = manager.add_tab(pinned, None);
        let plain_id = manager.add_tab(plain, None);
        assert_eq!(manager.tab_count(), 2);

        let _ = manager.commands(); // drain setup commands
        manager.remove_tab(pinned_id);

        assert_eq!(manager.tab_count(), 1, "the pinned tab must be gone");
        assert!(
            manager
                .commands()
                .iter()
                .any(|c| matches!(c, TabCommand::Close(id) if *id == pinned_id)),
            "closing a pinned tab must emit TabCommand::Close so the UI tears down its chip and page"
        );
        assert_eq!(manager.order(), vec![plain_id]);
        assert!(manager.get_tab(pinned_id).is_none());
    }

    /// Regression: reordering an unknown/stale tab id must not panic.
    /// Fixture: strip order is [P1 P2 U1 U2 U3], pinned tabs first (see `order`).
    fn strip() -> (GosubTabManager, Vec<TabId>) {
        let mut m = GosubTabManager::new();
        let mut ids = Vec::new();
        for (n, pinned) in [("P1", true), ("P2", true), ("U1", false), ("U2", false), ("U3", false)] {
            let mut tab = GosubTab::new(Url::parse("about:blank").unwrap(), n);
            tab.set_pinned(pinned);
            ids.push(m.add_tab(tab, None));
        }
        (m, ids)
    }

    /// The emitted `Insert` position must be a STRIP index, not an index into the tab's own
    /// list. With pinned tabs present the two differ, and the view applies it to the strip.
    #[test]
    fn add_tab_emits_a_strip_index_not_a_list_index() {
        let (mut m, _ids) = strip(); // [P1 P2 U1 U2 U3]
        let _ = m.commands(); // drain setup commands

        let new = GosubTab::new(Url::parse("about:blank").unwrap(), "new");
        let new_id = m.add_tab(new, None);

        // Appended at the end of the strip: 2 pinned + 3 unpinned => index 5.
        assert_eq!(m.order().last(), Some(&new_id), "new tab should be last in the strip");
        let pos = m.commands().iter().find_map(|c| match c {
            TabCommand::Insert(id, p) if *id == new_id => Some(*p),
            _ => None,
        });
        assert_eq!(pos, Some(5), "emitted position must be the strip index, not the unpinned index (2)");
        assert_eq!(m.order().iter().position(|id| *id == new_id), Some(5));
    }

    /// A caller-supplied position is a strip index too (the shell derives it from the tab bar),
    /// so it must be translated into the target list rather than used as a local index.
    #[test]
    fn add_tab_accepts_a_strip_index_for_its_position() {
        let (mut m, ids) = strip(); // [P1 P2 U1 U2 U3]
        let (p1, p2, u1) = (ids[0], ids[1], ids[2]);

        // Strip index 3 is "just after U1" — i.e. the second unpinned slot.
        let new = GosubTab::new(Url::parse("about:blank").unwrap(), "new");
        let new_id = m.add_tab(new, Some(3));

        assert_eq!(m.order()[0], p1);
        assert_eq!(m.order()[1], p2);
        assert_eq!(m.order()[2], u1);
        assert_eq!(m.order()[3], new_id, "should land at the requested strip position");
        assert!(!m.get_tab(new_id).unwrap().is_pinned());
    }

    /// A strip index pointing into the pinned run clamps to the first unpinned slot rather
    /// than making the tab pinned — the same boundary rule `reorder` follows.
    #[test]
    fn add_tab_clamps_a_position_inside_the_pinned_run() {
        let (mut m, ids) = strip(); // [P1 P2 U1 U2 U3]
        let (p1, p2) = (ids[0], ids[1]);

        let new = GosubTab::new(Url::parse("about:blank").unwrap(), "new");
        let new_id = m.add_tab(new, Some(0)); // would be among the pinned tabs

        assert_eq!(m.order()[0], p1, "pinned tabs keep the front of the strip");
        assert_eq!(m.order()[1], p2);
        assert_eq!(m.order()[2], new_id, "clamped to the first unpinned slot");
        assert!(!m.get_tab(new_id).unwrap().is_pinned());
    }

    #[test]
    fn reorder_moves_within_the_unpinned_list() {
        let (mut m, ids) = strip();
        let (p1, p2, u1, u2, u3) = (ids[0], ids[1], ids[2], ids[3], ids[4]);
        assert_eq!(m.order(), vec![p1, p2, u1, u2, u3]);

        // Strip index 4 is U3's slot: move U1 to the end of the unpinned run.
        m.reorder(u1, 4);
        assert_eq!(m.order(), vec![p1, p2, u2, u3, u1]);
    }

    #[test]
    fn reorder_clamps_at_the_pinned_boundary_instead_of_pinning() {
        let (mut m, ids) = strip();
        let (p1, p2, u1, u2, u3) = (ids[0], ids[1], ids[2], ids[3], ids[4]);

        // Drag U3 to the very front of the strip. It must stop at the first unpinned slot,
        // not jump into the pinned run and not become pinned.
        m.reorder(u3, 0);
        assert_eq!(m.order(), vec![p1, p2, u3, u1, u2]);
        assert!(!m.get_tab(u3).unwrap().is_pinned());

        // Symmetrically, a pinned tab dragged past the end stays inside the pinned run.
        m.reorder(p1, 4);
        assert_eq!(m.order(), vec![p2, p1, u3, u1, u2]);
        assert!(m.get_tab(p1).unwrap().is_pinned());
    }

    #[test]
    fn reorder_to_the_current_slot_emits_nothing() {
        let (mut m, ids) = strip();
        let u2 = ids[3];
        let before = m.order();
        let _ = m.commands(); // drain the Insert commands from setup (`commands` takes the queue)
        m.reorder(u2, 3); // U2 is already at strip index 3
        assert_eq!(m.order(), before);
        assert!(m.commands().is_empty(), "a no-op reorder must not emit a Move");
    }

    #[test]
    fn reorder_of_an_unknown_tab_is_a_noop() {
        let mut manager = GosubTabManager::new();
        let tab = GosubTab::new(Url::parse("about:blank").unwrap(), "only");
        let tab_id = manager.add_tab(tab, None);

        // An id that was never added, and one that has just been removed.
        manager.reorder(TabId::new(), 0);
        manager.remove_tab(tab_id);
        manager.reorder(tab_id, 0);

        assert_eq!(manager.tab_count(), 0);
    }

    #[test]
    fn move_beside_a_later_tab_lands_on_the_side_it_was_dropped() {
        let (mut m, ids) = strip();
        let (p1, p2, u1, u2, u3) = (ids[0], ids[1], ids[2], ids[3], ids[4]);

        m.move_beside(u1, u3, false);
        assert_eq!(m.order(), vec![p1, p2, u2, u1, u3]);

        m.move_beside(u1, u3, true);
        assert_eq!(m.order(), vec![p1, p2, u2, u3, u1]);
    }

    #[test]
    fn move_beside_an_earlier_tab_lands_on_the_side_it_was_dropped() {
        let (mut m, ids) = strip();
        let (p1, p2, u1, u2, u3) = (ids[0], ids[1], ids[2], ids[3], ids[4]);

        m.move_beside(u3, u1, false);
        assert_eq!(m.order(), vec![p1, p2, u3, u1, u2]);

        m.move_beside(u2, u3, true);
        assert_eq!(m.order(), vec![p1, p2, u3, u2, u1]);
    }

    #[test]
    fn move_beside_a_neighbour_on_the_near_side_stays_put() {
        let (mut m, ids) = strip();
        let (u1, u2) = (ids[2], ids[3]);
        let before = m.order();
        let _ = m.commands();

        // U1 already sits just before U2, and U2 just after U1.
        m.move_beside(u1, u2, false);
        m.move_beside(u2, u1, true);
        assert_eq!(m.order(), before);
        assert!(m.commands().is_empty());
    }

    #[test]
    fn move_beside_itself_is_a_noop() {
        let (mut m, ids) = strip();
        let u2 = ids[3];
        let before = m.order();
        let _ = m.commands();

        m.move_beside(u2, u2, false);
        m.move_beside(u2, u2, true);
        assert_eq!(m.order(), before);
        assert!(m.commands().is_empty());
    }

    #[test]
    fn move_beside_reorders_pinned_tabs_among_themselves() {
        let (mut m, ids) = strip();
        let (p1, p2, u1, u2, u3) = (ids[0], ids[1], ids[2], ids[3], ids[4]);

        m.move_beside(p1, p2, true);
        assert_eq!(m.order(), vec![p2, p1, u1, u2, u3]);
        assert!(m.get_tab(p1).unwrap().is_pinned());
    }

    #[test]
    fn move_beside_clamps_at_the_pinned_boundary() {
        let (mut m, ids) = strip();
        let (p1, p2, u1, u2, u3) = (ids[0], ids[1], ids[2], ids[3], ids[4]);

        // An unpinned tab dropped on the first pinned tab stops at the first unpinned slot.
        m.move_beside(u3, p1, false);
        assert_eq!(m.order(), vec![p1, p2, u3, u1, u2]);
        assert!(!m.get_tab(u3).unwrap().is_pinned());

        // A pinned tab dropped on the last unpinned tab stops at the last pinned slot.
        m.move_beside(p1, u2, true);
        assert_eq!(m.order(), vec![p2, p1, u3, u1, u2]);
        assert!(m.get_tab(p1).unwrap().is_pinned());
    }

    #[test]
    fn move_beside_reports_the_move_as_a_strip_index() {
        let (mut m, ids) = strip();
        let (u1, u3) = (ids[2], ids[4]);
        let _ = m.commands();

        m.move_beside(u1, u3, true);
        let commands = m.commands();
        assert!(matches!(commands.as_slice(), [TabCommand::Move(id, 4)] if *id == u1));
    }

    #[test]
    fn move_beside_an_unknown_tab_is_a_noop() {
        let (mut m, ids) = strip();
        let u1 = ids[2];
        let before = m.order();
        let _ = m.commands();

        m.move_beside(TabId::new(), u1, false);
        m.move_beside(u1, TabId::new(), true);
        assert_eq!(m.order(), before);
        assert!(m.commands().is_empty());
    }

    #[test]
    fn landing_beside_names_the_dropped_on_tab_within_a_list() {
        let (m, ids) = strip();
        let (p1, p2, u1, u2, u3) = (ids[0], ids[1], ids[2], ids[3], ids[4]);

        assert_eq!(m.landing_beside(u1, u3, true), Some((u3, true)));
        assert_eq!(m.landing_beside(u1, u3, false), Some((u2, true)), "between U2 and U3");
        assert_eq!(m.landing_beside(u3, u1, false), Some((u1, false)));
        assert_eq!(m.landing_beside(p2, p1, false), Some((p1, false)));
    }

    #[test]
    fn landing_beside_is_none_when_the_tab_stays_put() {
        let (m, ids) = strip();
        let (u1, u2) = (ids[2], ids[3]);

        assert_eq!(m.landing_beside(u1, u2, false), None);
        assert_eq!(m.landing_beside(u2, u1, true), None);
        assert_eq!(m.landing_beside(u2, u2, true), None);
        assert_eq!(m.landing_beside(TabId::new(), u2, true), None);
        assert_eq!(m.landing_beside(u2, TabId::new(), true), None);
    }

    #[test]
    fn landing_beside_names_the_boundary_tab_for_a_drop_across_it() {
        let (m, ids) = strip();
        let (p1, p2, u1, u2, u3) = (ids[0], ids[1], ids[2], ids[3], ids[4]);

        // U3 dropped on P1 lands before U1, the first unpinned tab.
        assert_eq!(m.landing_beside(u3, p1, false), Some((u1, false)));
        // P1 dropped on U2 lands after P2, the last pinned tab.
        assert_eq!(m.landing_beside(p1, u2, true), Some((p2, true)));
        // U1 dropped on P2 is already at the first unpinned slot.
        assert_eq!(m.landing_beside(u1, p2, true), None);
    }

    #[test]
    fn landing_beside_agrees_with_move_beside() {
        let (m, ids) = strip();
        for &tab in &ids {
            for &target in &ids {
                for after in [false, true] {
                    let mut moved = GosubTabManager::new();
                    for &id in &m.order() {
                        moved.add_tab(m.get_tab(id).unwrap(), None);
                    }
                    let _ = moved.commands();
                    moved.move_beside(tab, target, after);
                    let order = moved.order();
                    let at = order.iter().position(|id| *id == tab).unwrap();

                    match m.landing_beside(tab, target, after) {
                        None => assert_eq!(order, m.order()),
                        Some((next_to, true)) => assert_eq!(order[at - 1], next_to),
                        Some((next_to, false)) => assert_eq!(order[at + 1], next_to),
                    }
                }
            }
        }
    }

    #[test]
    fn a_pinned_tab_is_refused_closing() {
        let (m, ids) = strip();
        assert_eq!(m.close_refusal(ids[0]), Some(CloseRefusal::Pinned));
        assert_eq!(m.close_refusal(ids[1]), Some(CloseRefusal::Pinned));
    }

    #[test]
    fn an_unpinned_tab_may_close() {
        let (m, ids) = strip();
        assert_eq!(m.close_refusal(ids[2]), None);
        assert_eq!(m.close_refusal(ids[4]), None);
    }

    #[test]
    fn a_pinned_tab_may_close_once_unpinned() {
        let (mut m, ids) = strip();
        m.unpin_tab(ids[0]);
        assert_eq!(m.close_refusal(ids[0]), None);
    }

    #[test]
    fn the_last_tab_is_refused_closing_pinned_or_not() {
        let mut m = GosubTabManager::new();
        let only = m.add_tab(GosubTab::new(Url::parse("about:blank").unwrap(), "only"), None);
        assert_eq!(m.close_refusal(only), Some(CloseRefusal::LastTab));

        m.pin_tab(only);
        assert_eq!(m.close_refusal(only), Some(CloseRefusal::LastTab));
    }

    #[test]
    fn test_pinned_tabs() {
        let mut manager = GosubTabManager::new();
        let tab1 = GosubTab::new(Url::parse("about:blank").unwrap(), "New tab 1");
        let tab2 = GosubTab::new(Url::parse("about:blank").unwrap(), "New tab 2");
        let mut tab3 = GosubTab::new(Url::parse("about:blank").unwrap(), "New tab 3");
        tab3.set_pinned(true);
        let tab4 = GosubTab::new(Url::parse("about:blank").unwrap(), "New tab 4");
        let mut tab5 = GosubTab::new(Url::parse("about:blank").unwrap(), "New tab 5");
        tab5.set_pinned(true);
        let tab6 = GosubTab::new(Url::parse("about:blank").unwrap(), "New tab 6");

        let tab1_id = manager.add_tab(tab1, None);
        let tab2_id = manager.add_tab(tab2, None);
        let tab3_id = manager.add_tab(tab3, None);
        let tab4_id = manager.add_tab(tab4, None);
        let tab5_id = manager.add_tab(tab5, None);
        let tab6_id = manager.add_tab(tab6, None);

        // Since some tabs are pinned, this is the ordering:
        // [ 3 5 1 2 4 6 ]
        assert_eq!(manager.pinned_tab_order, vec![tab3_id, tab5_id]);
        assert_eq!(manager.unpinned_tab_order, vec![tab1_id, tab2_id, tab4_id, tab6_id]);

        assert!(manager.is_most_left_unpinned_tab(tab1_id));
        assert!(!manager.is_most_left_unpinned_tab(tab2_id));
        assert!(manager.is_most_right_tab(tab6_id));
        assert!(!manager.is_most_right_tab(tab5_id));
    }

    #[test]
    fn test_closable_tabs_left_of_skips_pinned_tabs() {
        let mut manager = GosubTabManager::new();
        let tab1 = GosubTab::new(Url::parse("about:blank").unwrap(), "New tab 1");
        let tab2 = GosubTab::new(Url::parse("about:blank").unwrap(), "New tab 2");
        let mut tab3 = GosubTab::new(Url::parse("about:blank").unwrap(), "New tab 3");
        tab3.set_pinned(true);
        let tab4 = GosubTab::new(Url::parse("about:blank").unwrap(), "New tab 4");
        let mut tab5 = GosubTab::new(Url::parse("about:blank").unwrap(), "New tab 5");
        tab5.set_pinned(true);
        let tab6 = GosubTab::new(Url::parse("about:blank").unwrap(), "New tab 6");

        let tab1_id = manager.add_tab(tab1, None);
        let tab2_id = manager.add_tab(tab2, None);
        let tab3_id = manager.add_tab(tab3, None);
        let tab4_id = manager.add_tab(tab4, None);
        let tab5_id = manager.add_tab(tab5, None);
        let tab6_id = manager.add_tab(tab6, None);

        // Visible ordering is [ 3 5 1 2 4 6 ], with 3 and 5 pinned.
        assert_eq!(manager.order(), vec![tab3_id, tab5_id, tab1_id, tab2_id, tab4_id, tab6_id]);

        // Only the unpinned tabs to the left are closed; the pinned ones are spared.
        assert_eq!(manager.closable_tabs_left_of(tab4_id), vec![tab1_id, tab2_id]);
        assert_eq!(manager.closable_tabs_left_of(tab6_id), vec![tab1_id, tab2_id, tab4_id]);

        // Leftmost unpinned tab has only pinned tabs before it, so nothing is closable.
        assert!(manager.closable_tabs_left_of(tab1_id).is_empty());

        // The tab itself is never included.
        assert!(!manager.closable_tabs_left_of(tab4_id).contains(&tab4_id));
    }
}

#[cfg(test)]
mod active_tests {
    use super::*;
    use url::Url;

    fn tab(url: &str) -> GosubTab {
        GosubTab::new(Url::parse(url).unwrap(), "t")
    }

    #[test]
    fn the_first_tab_is_active_without_anyone_saying_so() {
        let mut m = GosubTabManager::new();
        assert_eq!(m.active(), None);
        let id = m.add_tab(tab("https://a.example/"), None);
        assert_eq!(m.active(), Some(id));
    }

    #[test]
    fn later_tabs_do_not_steal_focus_by_being_opened() {
        let mut m = GosubTabManager::new();
        let first = m.add_tab(tab("https://a.example/"), None);
        m.add_tab(tab("https://b.example/"), None);
        assert_eq!(m.active(), Some(first));
    }

    #[test]
    fn closing_the_active_tab_hands_over_to_a_neighbour() {
        let mut m = GosubTabManager::new();
        let first = m.add_tab(tab("https://a.example/"), None);
        let second = m.add_tab(tab("https://b.example/"), None);
        m.set_active(second);
        m.remove_tab(second);
        assert_eq!(m.active(), Some(first));
    }

    #[test]
    fn closing_the_last_tab_leaves_no_active_tab_rather_than_a_dangling_id() {
        let mut m = GosubTabManager::new();
        let only = m.add_tab(tab("https://a.example/"), None);
        m.remove_tab(only);
        assert_eq!(m.active(), None);
    }

    #[test]
    fn mark_active_records_without_queueing_another_switch() {
        let mut m = GosubTabManager::new();
        let a = m.add_tab(tab("https://a.example/"), None);
        let b = m.add_tab(tab("https://b.example/"), None);
        let _ = m.commands();
        m.mark_active(b);
        assert_eq!(m.active(), Some(b));
        // No Activate command: replaying one would switch tabs again and re-mark, forever.
        assert!(
            !m.commands().iter().any(|c| matches!(c, TabCommand::Activate(_))),
            "mark_active must not queue an Activate"
        );
        assert_ne!(a, b);
    }
}
