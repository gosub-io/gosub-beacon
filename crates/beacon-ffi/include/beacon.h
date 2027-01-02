/*
 * Gosub Beacon — C ABI over beacon-core.
 *
 * A chrome written in Swift, C# or anything else that speaks C drives the browser through
 * this header. The browser itself — tabs, navigation, history, downloads — lives in Rust
 * and is shared by every shell.
 *
 * Four rules the whole boundary rests on:
 *
 *   1. The shell keeps no state. It asks: beacon_tab_count, beacon_tab_at,
 *      beacon_tab_title. Two lists that can disagree is a bug this project has already
 *      had; there is one owner and you ask it every time.
 *
 *   2. Events are pulled, never pushed. Call beacon_poll_events from your run loop. There
 *      are no callbacks, because a callback would fire on whichever Rust thread noticed
 *      and both AppKit and WinUI insist on the UI thread.
 *
 *   3. Call everything from one thread — your UI thread. The engine's own work happens on
 *      background threads it manages itself and never touches these types.
 *
 *   4. Strings returned to you are yours to free with beacon_string_free. Strings inside
 *      a BeaconEvent are borrowed, and stop being valid at the next beacon_poll_events.
 *
 * This header is written by hand rather than generated, so it can carry that reasoning.
 * examples/smoke.c compiles against it, which is what stops it drifting from the Rust.
 */

#ifndef BEACON_H
#define BEACON_H

#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

/* An open browser. Create with beacon_new, destroy with beacon_free. */
typedef struct BeaconBrowser BeaconBrowser;

/* A tab. 0 is never a valid tab, so it doubles as "none". Stays valid until the tab is
 * closed; do not assume anything about the numbering. */
typedef uint64_t BeaconTabId;

typedef struct {
    /* Profile directory (cookies, history, settings). NULL for the platform default:
     * ~/.local/share/gosub-beacon on Linux, ~/Library/Application Support on macOS.
     * UTF-8. A process runs one profile: the first beacon_new that opens its folder
     * picks it, and a later one naming a different folder returns NULL. A folder that
     * cannot be opened (in use, its key elsewhere) is not kept, so another can be tried. */
    const char *user_data_dir;
    /* Ephemeral cookies and storage, nothing written to history. */
    bool private_mode;
} BeaconConfig;

typedef enum {
    BEACON_REDRAW = 0,             /* a new frame is ready; re-acquire and repaint       */
    BEACON_TABS_CHANGED = 1,       /* the tab strip needs rebuilding                     */
    BEACON_ACTIVE_TAB_CHANGED = 2, /* `tab` is now frontmost                             */
    BEACON_TITLE_CHANGED = 3,      /* `text` is the new title                            */
    BEACON_URL_CHANGED = 4,        /* `text` is the new URL                              */
    BEACON_LOADING_CHANGED = 5,    /* `number` is 1 while loading, 0 when done           */
    BEACON_PROGRESS = 6,           /* `number` is 0..1, or -1 to clear the indicator     */
    BEACON_FAVICON_CHANGED = 7,    /* re-read the icon for `tab`                         */
    BEACON_NAV_STATE_CHANGED = 8,  /* back/forward availability changed                  */
    BEACON_HOVER_URL = 9,          /* `text` is the link under the pointer, or NULL      */
    BEACON_CURSOR_CHANGED = 10,    /* `number`: 0 default, 1 pointer, 2 text             */
    BEACON_DOWNLOAD_OFFERED = 11,  /* `text` suggested filename, `number` the offer id   */
    BEACON_TAB_CRASHED = 12,       /* `text` is the reason; the tab is still in the strip */
    BEACON_LOG = 13,               /* `text` is worth showing a developer                */
    BEACON_DOWNLOAD_CHANGED = 14,  /* `number` is the download id; re-read its progress  */
    /* A navigation failed; `text` is "<url>: <error>". The tab already holds the error
     * page -- this is for a status line, not for you to draw anything. */
    BEACON_NAVIGATION_FAILED = 15,
    /* An answer to beacon_hit_test; `number` is the token you were given. Read it with
     * beacon_hit_link and friends before the next hit test replaces it. */
    BEACON_HIT_TEST = 16,
    /* The user activated an input that opens a picker in `tab`. `number` is the kind: 0
     * colour, 1 date, 2 time, 3 datetime-local, 4 month, 5 week (BeaconPickerKind); `text`
     * is the control's current value, sanitised: #rrggbb for a colour, the ISO form for the
     * date kinds (2026-09-15, 10:35, 2026-09-15T10:35, 2026-09, 2026-W38), or empty. Where
     * to put the picker and the control's min/max/step are read with beacon_picker_anchor
     * and friends. Answer with beacon_picker_set as the choice moves and beacon_picker_close
     * when the picker goes away. */
    BEACON_PICKER = 17,
    /* A gemini server showed another certificate than on the first visit, and the load in
     * `tab` was refused. `text` is the new certificate's SHA-256 as AB:CD:..., `number` a
     * question id. Answer with beacon_certificate_trust or beacon_question_dismiss. */
    BEACON_CERTIFICATE_CHANGED = 18,
    /* A gemini server asked for a client certificate, and the load in `tab` failed.
     * `text` is the server's message, `number` a question id. Answer with
     * beacon_identity_make or beacon_question_dismiss. */
    BEACON_IDENTITY_ASKED = 19,
    /* As BEACON_IDENTITY_ASKED, but the server refused the identity it was given. Answer
     * with beacon_identity_make (a new one in its place), beacon_identity_forget, or
     * beacon_question_dismiss. */
    BEACON_IDENTITY_REFUSED = 20,
    /* A text field in `tab` copied or cut `text` (Ctrl+C / Ctrl+X, Cmd on the Mac). Put it
     * on the system clipboard. */
    BEACON_CLIPBOARD_WRITE = 21,
    /* A text field in `tab` asked for a paste. Read the clipboard's text and send it with
     * beacon_text_input; send nothing when it holds no text. */
    BEACON_PASTE_REQUESTED = 22,
    /* A form submit in `tab` was stopped: a control fails its constraints (required,
     * pattern, a length, a range) and has the focus now. `text` says why; show it next to
     * the control, whose box beacon_form_invalid_anchor gives. Nothing was sent. */
    BEACON_FORM_INVALID = 23,
    /* The question before a name goes to the system's DNS came, was replaced by another, or
     * is gone: read beacon_dns_question again. Only after beacon_enable_dns_question. */
    BEACON_DNS_QUESTION_CHANGED = 24
} BeaconEventKind;

typedef struct {
    BeaconEventKind kind;
    /* The tab this concerns, or 0 if it is not about one tab. */
    BeaconTabId tab;
    /* Borrowed until the next beacon_poll_events. NULL when the event carries no text.
     * Copy it if you need to keep it. */
    const char *text;
    double number;
} BeaconEvent;

typedef struct {
    /* BGRA, premultiplied alpha, `stride` bytes per row. Borrowed until
     * beacon_release_frame — do not free, do not keep. */
    const uint8_t *pixels;
    uint32_t width;  /* in device pixels, i.e. already multiplied by dpr */
    uint32_t height;
    uint32_t stride;
    uint32_t dpr; /* device pixels per CSS pixel */
} BeaconFrame;

typedef enum { BEACON_BUTTON_LEFT = 0, BEACON_BUTTON_MIDDLE = 1, BEACON_BUTTON_RIGHT = 2 } BeaconButton;

/* A rectangle in the page: unzoomed CSS px from the top-left of the viewport, the same
 * space beacon_mouse_down takes its coordinates in. Multiply by beacon_zoom to land on the
 * screen. */
typedef struct {
    float x;
    float y;
    float width;
    float height;
} BeaconRect;

/* ── lifecycle ─────────────────────────────────────────────────────────────── */

/* NULL if the engine could not start; beacon_last_error then says why. `config` may be
 * NULL for defaults. */
BeaconBrowser *beacon_new(const BeaconConfig *config);
/* Why the last beacon_new returned NULL, as a sentence for the user (another Beacon has the
 * profile, the keychain did not answer, ...). NULL after a beacon_new that worked.
 * beacon_last_error_hint says what the user can do about it, NULL when there is nothing to
 * suggest; beacon_last_error_detail is the underlying error, for a bug report. Show the
 * reason and the hint, offer to try again. Free each with beacon_string_free. */
char *beacon_last_error(void);
char *beacon_last_error_hint(void);
char *beacon_last_error_detail(void);
void beacon_free(BeaconBrowser *browser);
/* Free a string this library returned. NULL is fine. */
void beacon_string_free(char *s);

/* Whether this browser is a private session, as asked for in BeaconConfig. Cookies, local
 * storage and session storage are in memory only and no visited history is recorded;
 * bookmarks and settings are still the shared persistent ones, as in every mainstream
 * browser. Ask rather than remember which handle is which. */
bool beacon_is_private(BeaconBrowser *browser);

/* ── tabs ──────────────────────────────────────────────────────────────────── */

/* Open a tab and start loading. Returns 0 if the URL could not be parsed or the window is at
 * useragent.tab.max_opened. Accepts what a user would type: "example.com", "gosub://home",
 * "/etc/hosts". */
BeaconTabId beacon_open_tab(BeaconBrowser *browser, const char *url);
/* Open a tab immediately after `after` rather than at the end of the strip -- what "New Tab
 * to the Right" and "Duplicate Tab" mean. Falls back to the end when `after` is not a tab.
 * Returns 0 like beacon_open_tab, at useragent.tab.max_opened too. */
BeaconTabId beacon_open_tab_after(BeaconBrowser *browser, const char *url, BeaconTabId after);
/* Refuses to close the last tab, as the GTK shell does. */
void beacon_close_tab(BeaconBrowser *browser, BeaconTabId tab);
/* Also suspends drawing in the tab being left and resumes it in this one, so background
 * tabs are not still painting at 30fps. */
void beacon_activate_tab(BeaconBrowser *browser, BeaconTabId tab);
/* Bring back the most recently closed tab, at the position it was closed from. 0 when
 * there is nothing to reopen, or at useragent.tab.max_opened (the tab stays closed then and
 * can be reopened later). */
BeaconTabId beacon_reopen_closed_tab(BeaconBrowser *browser);

size_t beacon_tab_count(BeaconBrowser *browser);
/* In strip order; 0 if `index` is out of range. */
BeaconTabId beacon_tab_at(BeaconBrowser *browser, size_t index);
BeaconTabId beacon_active_tab(BeaconBrowser *browser);

/* Free the result with beacon_string_free. NULL if the tab is gone. */
char *beacon_tab_title(BeaconBrowser *browser, BeaconTabId tab);
char *beacon_tab_url(BeaconBrowser *browser, BeaconTabId tab);

bool beacon_tab_is_loading(BeaconBrowser *browser, BeaconTabId tab);
bool beacon_tab_can_go_back(BeaconBrowser *browser, BeaconTabId tab);
bool beacon_tab_can_go_forward(BeaconBrowser *browser, BeaconTabId tab);

/* Load progress 0..1, or -1 when nothing is loading or the server never sent a length —
 * show an indeterminate indicator for -1 rather than a full bar. */
double beacon_tab_progress(BeaconBrowser *browser, BeaconTabId tab);

/* The favicon exactly as the site served it, usually PNG or ICO; you decode it. NULL and
 * *out_len = 0 when the tab has none. Borrowed until the NEXT call to this function, like
 * event strings — copy it into an NSImage and forget the pointer. */
const uint8_t *beacon_tab_favicon(BeaconBrowser *browser, BeaconTabId tab, size_t *out_len);

bool beacon_tab_is_pinned(BeaconBrowser *browser, BeaconTabId tab);
/* Pinned tabs sit at the left of the strip and resist closing. That rule lives in the
 * browser, not in your shell. */
void beacon_set_tab_pinned(BeaconBrowser *browser, BeaconTabId tab, bool pinned);
/* What a drag in the tab bar means. `index` is a strip position. */
void beacon_move_tab(BeaconBrowser *browser, BeaconTabId tab, size_t index);

/* ── commands ──────────────────────────────────────────────────────────────── */

void beacon_navigate(BeaconBrowser *browser, BeaconTabId tab, const char *url);
/* What to load for `text`, typed into the address bar: the search engine's results
 * (useragent.search.engine) for words, the address otherwise. Pass the result to
 * beacon_navigate or beacon_open_tab. Only for typed text: a bookmark or a link goes to
 * those as it is. Free with beacon_string_free; NULL if `text` is not UTF-8. */
char *beacon_resolve_typed(BeaconBrowser *browser, const char *text);
/* These act on the active tab: the browser knows which that is, so the shell need not. */
void beacon_back(BeaconBrowser *browser);
void beacon_forward(BeaconBrowser *browser);
void beacon_reload(BeaconBrowser *browser, bool ignore_cache);
void beacon_stop(BeaconBrowser *browser);

/* ── input ─────────────────────────────────────────────────────────────────── */

/* Page area in CSS pixels, plus device pixels per CSS pixel (NSView.backingScaleFactor,
 * or 1.0 if you have no idea). Send this whenever your view resizes or moves between
 * displays; nothing renders until the engine knows how big the page is.
 *
 * Get `scale` wrong and text looks blurry: the page is rasterized at 1x and stretched onto
 * a 2x surface. It is not the font rendering. */
void beacon_set_viewport(BeaconBrowser *browser, BeaconTabId tab, uint32_t width, uint32_t height, float scale);
void beacon_mouse_move(BeaconBrowser *browser, BeaconTabId tab, float x, float y);
void beacon_mouse_down(BeaconBrowser *browser, BeaconTabId tab, float x, float y, BeaconButton button);
void beacon_mouse_up(BeaconBrowser *browser, BeaconTabId tab, float x, float y, BeaconButton button);
/* Deltas are in CSS pixels. Set `precise` for a device that already reports smooth,
 * pixel-exact motion (a trackpad): those deltas are applied at once. Wheel notches pass
 * false and the engine animates them. */
void beacon_scroll(BeaconBrowser *browser, BeaconTabId tab, float delta_x, float delta_y, bool precise);

/* Page zoom, 1.0 = 100%, clamped to 0.25..5.0. Keep sending the view's UNZOOMED size to
 * beacon_set_viewport; zoom is applied on this side, so the two never drift apart. */
void beacon_set_zoom(BeaconBrowser *browser, BeaconTabId tab, float zoom);
float beacon_zoom(BeaconBrowser *browser, BeaconTabId tab);

/* Modifier bits for the key functions. BEACON_MOD_META is Command on macOS. */
#define BEACON_MOD_SHIFT 1u
#define BEACON_MOD_CONTROL 2u
#define BEACON_MOD_ALT 4u
#define BEACON_MOD_META 8u

/* `key` and `code` are the web's own names: KeyboardEvent.key ("a", "Enter", "ArrowLeft")
 * and KeyboardEvent.code, the physical key ("KeyA"). Your shell does that mapping because
 * only your shell knows the keyboard layout — on AZERTY the "a" key is "KeyQ", and nothing
 * on this side can work that out. `code` may be NULL.
 *
 * Send beacon_text_input for what was actually typed. On macOS that is what
 * NSTextInputClient hands you, and it is the only route by which dead keys, CJK input
 * methods and emoji reach the page intact — do not synthesise it from key names. */
void beacon_key_down(BeaconBrowser *browser, BeaconTabId tab, const char *key, const char *code, uint32_t modifiers);
void beacon_key_up(BeaconBrowser *browser, BeaconTabId tab, const char *key, const char *code, uint32_t modifiers);
void beacon_text_input(BeaconBrowser *browser, BeaconTabId tab, const char *text);

/* ── bookmarks ─────────────────────────────────────────────────────────────── */

bool beacon_tab_is_bookmarked(BeaconBrowser *browser, BeaconTabId tab);
/* Returns the state it ended in. Internal gosub:// pages are never bookmarkable and
 * always return false. */
bool beacon_toggle_bookmark(BeaconBrowser *browser, BeaconTabId tab);

size_t beacon_bookmark_count(BeaconBrowser *browser);
/* Free with beacon_string_free; NULL when `index` is out of range. */
char *beacon_bookmark_url(BeaconBrowser *browser, size_t index);
char *beacon_bookmark_title(BeaconBrowser *browser, size_t index);

/* ── history ───────────────────────────────────────────────────────────────── */

/* Search visited pages, newest and most-visited first, and return the number of matches
 * (capped at `limit`). Read the rows with the accessors below; they stay valid until the
 * next search, which is what lets an address bar re-query on every keystroke.
 *
 * An empty query matches nothing rather than everything — a suggestion list for "" is a
 * history browser, not an autocomplete. */
size_t beacon_history_search(BeaconBrowser *browser, const char *query, size_t limit);
/* Free with beacon_string_free; NULL when out of range. */
char *beacon_history_url(BeaconBrowser *browser, size_t index);
char *beacon_history_title(BeaconBrowser *browser, size_t index);
uint64_t beacon_history_visit_count(BeaconBrowser *browser, size_t index);

/* Forget every visited page; bookmarks stay. */
void beacon_clear_history(BeaconBrowser *browser);
/* Forget every cookie, on disk too. Open pages keep what they already read. */
void beacon_clear_cookies(BeaconBrowser *browser);

/* ── developer panel ───────────────────────────────────────────────────────────
 *
 * Both of these follow the history pattern: take a snapshot, then read it by index. A panel
 * refreshing several times a second must not be walking a live table, and handing arrays of
 * structs across a C boundary is how lifetimes get interesting.
 *
 * The buffer behind them lives in beacon-core, shared with every other frontend, so a GTK
 * pane and an AppKit table show the same records rather than each keeping their own.
 */

/* Levels as the Rust `log` crate orders them: 1 is the loudest. */
#define BEACON_LOG_ERROR 1u
#define BEACON_LOG_WARN 2u
#define BEACON_LOG_INFO 3u
#define BEACON_LOG_DEBUG 4u
#define BEACON_LOG_TRACE 5u

/* Copy the newest `max` records and return how many are readable.
 *
 * What gets captured depends on BEACON_LOG / RUST_LOG, which default to warnings only. An
 * empty console usually means the level, not a broken panel. */
size_t beacon_log_snapshot(BeaconBrowser *browser, size_t max);
/* Free with beacon_string_free; NULL when out of range. */
char *beacon_log_message(BeaconBrowser *browser, size_t index);
/* The emitting crate or module — what you filter a busy log by. */
char *beacon_log_target(BeaconBrowser *browser, size_t index);
uint32_t beacon_log_level(BeaconBrowser *browser, size_t index);
/* Milliseconds since the Unix epoch. Stored rather than formatted, because how a timestamp
 * should look is your shell's business and its locale's. */
uint64_t beacon_log_timestamp(BeaconBrowser *browser, size_t index);
/* Process-wide: there is one logger, so every window's console clears together. */
void beacon_log_clear(BeaconBrowser *browser);
/* Log a line from the shell at a BEACON_LOG_* level, into the engine's log: stderr, beacon.log
 * in the profile, and this console. Needs no browser. */
void beacon_log_write(uint32_t level, const char *message);

/* One row of the engine's timing table, in microseconds. */
typedef struct {
    uint64_t count;
    uint64_t total_us;
    uint64_t min_us;
    uint64_t max_us;
    uint64_t avg_us;
    uint64_t p50_us;
    uint64_t p75_us;
    uint64_t p95_us;
    uint64_t p99_us;
} BeaconTiming;

/* Snapshot the engine's timing table, slowest namespace first, and return its size. Zero
 * when the engine was built without its `timing` feature — that compiles the whole
 * subsystem out, so it is nothing to show rather than an error. */
size_t beacon_timing_snapshot(BeaconBrowser *browser);
/* e.g. "html5.parse", "net.fetch.css". Free with beacon_string_free. */
char *beacon_timing_namespace(BeaconBrowser *browser, size_t index);
/* False when out of range, leaving *out untouched. */
bool beacon_timing_at(BeaconBrowser *browser, size_t index, BeaconTiming *out);
/* What that namespace measures, in a sentence -- for a tooltip beside the row. NULL for a
 * namespace the engine does not know (one a caller timed by hand), rather than the name
 * repeated back. Free with beacon_string_free. */
char *beacon_timing_describes(BeaconBrowser *browser, size_t index);
/* Start measuring again from nothing — time one navigation, not every one since launch. */
void beacon_timing_reset(BeaconBrowser *browser);


/* ── the network panel ─────────────────────────────────────────────────────────
 *
 * Same shape as the snapshots above: copy, then read by index. The rows are folded
 * together from the engine's resource events in beacon-core, so this pane and the GTK one
 * show the same requests rather than each learning to read the engine.
 */

/* A field the engine never reported, as distinct from one that is really zero: a request
 * that resolved nothing (a pooled connection, a cache hit, a file: load) is not one that
 * resolved in no time. `connection` on the row says which it was. */
#define BEACON_ABSENT UINT64_MAX

typedef enum {
    BEACON_REQUEST_QUEUED = 0,
    BEACON_REQUEST_RUNNING = 1,
    BEACON_REQUEST_FINISHED = 2,
    BEACON_REQUEST_FAILED = 3,
    BEACON_REQUEST_CANCELLED = 4
} BeaconRequestState;

/* How far an unfinished request got. "Loading" for thirty seconds says nothing; *where* it
 * has been loading for thirty seconds says everything -- stuck before the connection is a
 * host problem, stuck after the request went out is a server that answered nothing, stuck
 * part way through the body is a transfer that died mid-stream. */
typedef enum {
    BEACON_PHASE_QUEUED = 0,
    BEACON_PHASE_OPENING = 1,
    BEACON_PHASE_CONNECTING = 2,
    BEACON_PHASE_WAITING = 3,
    BEACON_PHASE_RECEIVING = 4,
    BEACON_PHASE_DONE = 5
} BeaconRequestPhase;

/* What the HTTP cache did with a hop. 0 is "nothing reported". */
typedef enum {
    BEACON_CACHE_NONE = 0,
    BEACON_CACHE_HIT = 1,          /* used a stored response without contacting the server */
    BEACON_CACHE_VALIDATED = 2,    /* revalidated: the server answered 304                 */
    BEACON_CACHE_STORED = 3,       /* the network's response was written to the cache      */
    BEACON_CACHE_INVALIDATED = 4,  /* stored responses for the URL were dropped            */
    BEACON_CACHE_OTHER = 5         /* an outcome this build does not know                  */
} BeaconCacheOutcome;

/* What a request did for a connection, which dns_us and connect_us alone cannot say: a cache
 * hit or a file: load has neither and made no connection at all. 0 is "nothing reported". */
typedef enum {
    BEACON_CONNECTION_UNREPORTED = 0,  /* no response (yet), joined another fetch, or a
                                        * scheme that connects without reporting it         */
    BEACON_CONNECTION_OPENED = 1,      /* resolved a name or dialled: dns_us / connect_us   */
    BEACON_CONNECTION_REUSED = 2,      /* sent and answered, nothing dialled: pooled        */
    BEACON_CONNECTION_CACHED = 3,      /* the HTTP cache answered, nothing was sent         */
    BEACON_CONNECTION_LOCAL = 4        /* file:, data:, blob:, about:, gosub:               */
} BeaconConnectionUse;

typedef struct {
    uint64_t started_ms;      /* first seen, ms since the epoch; rows are in this order   */
    uint64_t received_bytes;
    uint64_t content_length;  /* what the server said it would send; BEACON_ABSENT if not */
    uint64_t elapsed_us;      /* BEACON_ABSENT while still in flight                      */
    uint64_t dns_us;          /* BEACON_ABSENT when nothing was resolved; see connection  */
    uint64_t connect_us;      /* encloses dns_us rather than following it                 */
    uint64_t headers_ms;      /* when the response headers landed, same clock as started  */
    uint32_t status;          /* 0 until a response line arrives                          */
    BeaconRequestState state;
    BeaconRequestPhase phase;
    /* What it did for a connection; beacon_net_connection_note says it in words. */
    BeaconConnectionUse connection;
    size_t request_header_count;
    size_t response_header_count;
    size_t redirect_count;
    bool has_body;
    bool body_truncated;      /* the response continued past the captured preview         */
    bool body_evicted;        /* captured, then dropped for budget -- say so, it differs  */
    /* How the cache answered the hop the row ends on: HIT, VALIDATED, or NONE when the bytes
     * came from the network. What a status column marks as "(cache)". */
    BeaconCacheOutcome cache_answer;
    /* How many entries each detail list holds, for the indexed getters below. */
    size_t cache_count;
    size_t auth_count;
    size_t upgrade_count;
    size_t change_count;
    size_t retry_count;
    size_t preflight_count;
} BeaconRequest;

/* Copy the requests for `tab` -- or every tab when it is 0 -- and return how many. */
size_t beacon_net_snapshot(BeaconBrowser *browser, BeaconTabId tab);
bool beacon_net_at(BeaconBrowser *browser, size_t index, BeaconRequest *out);
/* Forget every recorded request. Process-wide: there is one recorder. */
void beacon_net_clear(BeaconBrowser *browser);
/* Copy response bodies as they arrive. Off by default, and meant to follow your panel's
 * visibility: a panel nobody has opened has no business holding page bodies in memory. */
void beacon_net_set_capture_bodies(BeaconBrowser *browser, bool enabled);
/* Show `cookie`, `authorization` and `proxy-authorization` rather than "[redacted]". Same
 * window as body capture: a request view that will not show you your own Cookie cannot
 * answer the question it was opened to answer. */
void beacon_net_set_show_sensitive_headers(BeaconBrowser *browser, bool enabled);
/* How many bytes of captured bodies are being held, across every request. */
size_t beacon_net_captured_body_bytes(BeaconBrowser *browser);

/* All free with beacon_string_free, and all NULL when there is nothing to say -- a request
 * that never reached the wire has no method, which is not an empty one. */
char *beacon_net_url(BeaconBrowser *browser, size_t index);
char *beacon_net_kind(BeaconBrowser *browser, size_t index);        /* document, script... */
char *beacon_net_initiator(BeaconBrowser *browser, size_t index);   /* navigation, parser  */
char *beacon_net_method(BeaconBrowser *browser, size_t index);
char *beacon_net_content_type(BeaconBrowser *browser, size_t index);
char *beacon_net_error(BeaconBrowser *browser, size_t index);
char *beacon_net_state_label(BeaconBrowser *browser, size_t index);
char *beacon_net_phase_label(BeaconBrowser *browser, size_t index);
/* What to suspect about a request stuck in this phase, in words for a person. */
char *beacon_net_phase_hint(BeaconBrowser *browser, size_t index);
/* Why a request shows no DNS or connect time: a reused connection, a cache hit, a local
 * scheme, or nothing reported. NULL when it opened a connection, whose timing says so. */
char *beacon_net_connection_note(BeaconBrowser *browser, size_t index);
/* "TLS", "timeout", "no connection" -- the kind of failure, when the stack classified it.
 * A status column showing this rather than "err" is the difference between a panel that
 * sends you somewhere and one that does not. */
char *beacon_net_failure_label(BeaconBrowser *browser, size_t index);
char *beacon_net_failure_hint(BeaconBrowser *browser, size_t index);
/* What would make the request succeed, and a link to the rule that refused it, when the
 * failure is precise enough to say -- today, a CORS refusal. NULL otherwise. */
char *beacon_net_failure_fix(BeaconBrowser *browser, size_t index);
char *beacon_net_failure_spec(BeaconBrowser *browser, size_t index);
/* For a failed TLS handshake: the host, and the SHA-256 fingerprint of the certificate it was
 * shown as "AB:CD:...". NULL for any other failure, and the fingerprint is NULL when the
 * server never presented a certificate. */
char *beacon_net_tls_host(BeaconBrowser *browser, size_t index);
char *beacon_net_tls_fingerprint(BeaconBrowser *browser, size_t index);
/* The captured body, decoded for display. NULL when none was captured: check body_evicted
 * to tell "dropped to stay in budget" from "never taken". */
char *beacon_net_body_text(BeaconBrowser *browser, size_t index);

char *beacon_net_request_header_name(BeaconBrowser *browser, size_t index, size_t header);
char *beacon_net_request_header_value(BeaconBrowser *browser, size_t index, size_t header);
char *beacon_net_response_header_name(BeaconBrowser *browser, size_t index, size_t header);
char *beacon_net_response_header_value(BeaconBrowser *browser, size_t index, size_t header);
uint32_t beacon_net_redirect_status(BeaconBrowser *browser, size_t index, size_t hop);
char *beacon_net_redirect_url(BeaconBrowser *browser, size_t index, size_t hop);

/* What happened to a request beyond sending it, one list each, read by `entry` up to the
 * matching *_count in BeaconRequest. Strings free with beacon_string_free and are NULL out of
 * range; numbers are 0, false, BEACON_CACHE_NONE or BEACON_ABSENT out of range. */
BeaconCacheOutcome beacon_net_cache_outcome(BeaconBrowser *browser, size_t index, size_t entry);
char *beacon_net_cache_label(BeaconBrowser *browser, size_t index, size_t entry);  /* "served from cache" */
char *beacon_net_cache_url(BeaconBrowser *browser, size_t index, size_t entry);
/* Each 401 or 407: the hop, its challenges as one line (Basic realm="staff", Bearer),
 * whether a proxy asked, and whether the hop was sent again with credentials. */
char *beacon_net_auth_url(BeaconBrowser *browser, size_t index, size_t entry);
char *beacon_net_auth_challenges(BeaconBrowser *browser, size_t index, size_t entry);
bool beacon_net_auth_is_proxy(BeaconBrowser *browser, size_t index, size_t entry);
bool beacon_net_auth_retried(BeaconBrowser *browser, size_t index, size_t entry);
/* Hops rewritten from http to https before they were sent, and why ("HSTS"). */
char *beacon_net_upgrade_from(BeaconBrowser *browser, size_t index, size_t entry);
char *beacon_net_upgrade_to(BeaconBrowser *browser, size_t index, size_t entry);
char *beacon_net_upgrade_reason(BeaconBrowser *browser, size_t index, size_t entry);
/* What a policy changed instead of refusing the request: a trimmed Referer, withheld
 * cookies, a stripped header. Most leave no trace in the response. */
char *beacon_net_change_url(BeaconBrowser *browser, size_t index, size_t entry);
char *beacon_net_change_label(BeaconBrowser *browser, size_t index, size_t entry);
/* Attempts that failed and were made again. The row's timings and response are the latest
 * attempt's. */
uint32_t beacon_net_retry_attempt(BeaconBrowser *browser, size_t index, size_t entry);  /* from 1 */
uint64_t beacon_net_retry_delay_us(BeaconBrowser *browser, size_t index, size_t entry);
char *beacon_net_retry_reason(BeaconBrowser *browser, size_t index, size_t entry);
/* CORS preflights: the hop, and how long the OPTIONS took -- BEACON_ABSENT while it is out
 * or when it failed outright. */
char *beacon_net_preflight_url(BeaconBrowser *browser, size_t index, size_t entry);
uint64_t beacon_net_preflight_us(BeaconBrowser *browser, size_t index, size_t entry);

/* ── what is under the pointer ─────────────────────────────────────────────── */

/* Ask what is at (x, y) in the page, in CSS pixels; returns a token, or 0. The answer
 * arrives as a BEACON_HIT_TEST event carrying the same token, and is then read with the
 * accessors below.
 *
 * Asynchronous because the engine answers from the layout tree on its own thread. A
 * context menu is why this exists: the hover URL only covers a pointer sitting still on a
 * link, and "Open Link in New Tab" has to know there is one under the click. */
uint64_t beacon_hit_test(BeaconBrowser *browser, BeaconTabId tab, float x, float y);
/* From the last answer. Free with beacon_string_free; NULL when there was none. */
char *beacon_hit_link(BeaconBrowser *browser);
char *beacon_hit_image(BeaconBrowser *browser);
char *beacon_hit_text(BeaconBrowser *browser);
/* Always NULL until text selection lands in the engine. */
char *beacon_hit_selection(BeaconBrowser *browser);
bool beacon_hit_is_editable(BeaconBrowser *browser);

/* ── pickers ───────────────────────────────────────────────────────────────── */

/* The engine draws no pickers of its own: an <input> of type color, date, time,
 * datetime-local, month or week that is clicked (or gets Enter/Space) arrives as a
 * BEACON_PICKER event and the shell opens whatever a picker looks like on its platform,
 * over the control. */

typedef enum {
    BEACON_PICKER_COLOR = 0,
    BEACON_PICKER_DATE = 1,
    BEACON_PICKER_TIME = 2,
    BEACON_PICKER_DATETIME_LOCAL = 3,
    BEACON_PICKER_MONTH = 4,
    BEACON_PICKER_WEEK = 5
} BeaconPickerKind;

/* The border box of the control that asked, from the last BEACON_PICKER event. False,
 * leaving *out untouched, when none has. */
bool beacon_picker_anchor(BeaconBrowser *browser, BeaconRect *out);

/* The border box of the control the last BEACON_FORM_INVALID was about. False, leaving
 * *out untouched, when no submit was stopped yet. */
bool beacon_form_invalid_anchor(BeaconBrowser *browser, BeaconRect *out);
/* The control's min, max and step attributes as written, from the last BEACON_PICKER
 * event, for greying out what the control would refuse. NULL when absent. Free with
 * beacon_string_free. */
char *beacon_picker_min(BeaconBrowser *browser);
char *beacon_picker_max(BeaconBrowser *browser);
char *beacon_picker_step(BeaconBrowser *browser);
/* The picker's current value: for a colour any CSS notation ("#663399", "rebeccapurple",
 * "rgb(102 51 153)"), for the date kinds the ISO form. The engine stores the control's
 * sanitised value (black for a colour it cannot parse, empty for a date that does not
 * exist, as the HTML spec says) and repaints, so call this on every change for a live
 * preview. Cancel is this with the value the event handed you, then close. */
void beacon_picker_set(BeaconBrowser *browser, BeaconTabId tab, const char *value);
/* The picker went away. Later beacon_picker_set calls are dropped until the next request,
 * so a stray callback from a closing panel cannot land on a control that has moved on. */
void beacon_picker_close(BeaconBrowser *browser, BeaconTabId tab);

/* ── the page's source ─────────────────────────────────────────────────────── */

/* Open the source of `tab` in a new tab, highlighted unless `raw`. Returns its handle.
 *
 * The same thing as opening "view-source:<url>": those addresses work through
 * beacon_open_tab and beacon_navigate too, so a typed address and this menu item cannot
 * come apart. Reload on such a tab fetches the source again.
 *
 * The engine fetches the bytes as the user's own navigation to the page would, with the
 * zone's cookies and cache, so the source of a page behind a login is the logged-in HTML. */
BeaconTabId beacon_view_source(BeaconBrowser *browser, BeaconTabId tab, bool raw);

/* ── a tab whose worker died ───────────────────────────────────────────────── */

/* Why the tab crashed, or NULL if it did not. A crashed tab keeps its place, its title and
 * its address: it is a tab that cannot draw, not a tab that is gone. Free with
 * beacon_string_free. */
char *beacon_tab_crash_reason(BeaconBrowser *browser, BeaconTabId tab);
/* Give it a new engine worker and reload what it was showing, keeping its handle and its
 * place in the strip. False when the tab is unknown, did not crash or the engine would not make one. */
bool beacon_revive_tab(BeaconBrowser *browser, BeaconTabId tab);

/* ── where forward leads ───────────────────────────────────────────────────── */

/* Snapshot the entries forward of where `tab` is, and return how many.
 *
 * Usually one -- the page you just came back from. More than one means the history forked:
 * you went back and then somewhere else, and both branches are still there. That is what a
 * press-and-hold on a Forward button offers. */
size_t beacon_forward_snapshot(BeaconBrowser *browser, BeaconTabId tab);
char *beacon_forward_url(BeaconBrowser *browser, size_t index);
/* Go to entry `index` of that snapshot rather than the branch the engine prefers. */
void beacon_forward_go(BeaconBrowser *browser, size_t index);

/* ── the previous session ──────────────────────────────────────────────────── */

/* The tabs the last session had open, newest state, in strip order. Returns how many.
 *
 * The file is written as the browser runs -- and never by a private session -- so there is
 * nothing to call on the way out. Restore this when your shell starts with no URL of its
 * own; that is what the GTK shell does. */
size_t beacon_session_snapshot(BeaconBrowser *browser);
char *beacon_session_url(BeaconBrowser *browser, size_t index);
bool beacon_session_pinned(BeaconBrowser *browser, size_t index);
bool beacon_session_active(BeaconBrowser *browser, size_t index);
/* Open session tab `index` at the end of the strip with the back/forward history it had,
 * and return its handle (0 for no such tab). Without a usable history it opens on
 * beacon_session_url(index), as beacon_open_tab would. */
BeaconTabId beacon_session_open(BeaconBrowser *browser, size_t index);

/* ── settings ──────────────────────────────────────────────────────────────────
 *
 * The engine's settings store, which GTK draws as a gosub://config page and a Mac shell
 * will want as a Preferences window. The ABI hands over rows -- key, description, type,
 * value, default, constraint, and the schema's label, unit, kind, choice labels and
 * restart flag -- and your shell decides what a boolean or a bounded number looks like on
 * its platform.
 */

typedef enum {
    BEACON_SETTING_BOOL = 0,
    BEACON_SETTING_INT = 1,
    BEACON_SETTING_UINT = 2,
    BEACON_SETTING_FLOAT = 3,
    BEACON_SETTING_STRING = 4,
    BEACON_SETTING_MAP = 5 /* a comma-separated list, edited as text */
} BeaconSettingType;

/* What a value means beyond its type. */
typedef enum {
    BEACON_SETTING_KIND_NONE = 0,
    BEACON_SETTING_KIND_COLOR = 1, /* a string "#rrggbb" or "#rrggbbaa": a color picker */
    BEACON_SETTING_KIND_SIZE = 2   /* bytes, shown and typed with a unit ("10 MiB") */
} BeaconSettingKind;

/* Snapshot the settings whose key matches `filter` (NULL or "" for all; a `*` makes it a
 * wildcard pattern, anything else is a case-insensitive substring), sorted. */
size_t beacon_settings_snapshot(BeaconBrowser *browser, const char *filter);
char *beacon_setting_key(BeaconBrowser *browser, size_t index);
char *beacon_setting_description(BeaconBrowser *browser, size_t index);
char *beacon_setting_value(BeaconBrowser *browser, size_t index);
char *beacon_setting_default(BeaconBrowser *browser, size_t index);
/* A short title ("Default size"), or NULL: show the key then. */
char *beacon_setting_label(BeaconBrowser *browser, size_t index);
/* The unit of a number ("px", "ms"), to show next to it, or NULL. */
char *beacon_setting_unit(BeaconBrowser *browser, size_t index);
/* The value as an editor shows it: a size as "10 MiB", anything else as
 * beacon_setting_value. beacon_setting_set reads either back. */
char *beacon_setting_value_text(BeaconBrowser *browser, size_t index);
/* The name of the value when it means something special ("off" for 0), or NULL. */
char *beacon_setting_value_name(BeaconBrowser *browser, size_t index);
/* The accepted values in one line ("left | right", "-1 | 0-9999"), or NULL. */
char *beacon_setting_constraint(BeaconBrowser *browser, size_t index);
BeaconSettingType beacon_setting_type(BeaconBrowser *browser, size_t index);
BeaconSettingKind beacon_setting_kind(BeaconBrowser *browser, size_t index);
/* Whether a change only shows after a restart (the engine reads it once): mark it. */
bool beacon_setting_needs_restart(BeaconBrowser *browser, size_t index);
/* Whether it differs from the default -- what an editor marks, and what makes a reset
 * control meaningful. */
bool beacon_setting_is_modified(BeaconBrowser *browser, size_t index);
/* Non-zero when the setting is restricted to literal choices: offer a popup, not a field.
 * Numbers too: a setting taking 1, 2, 4 or 8 has choices, not a range. */
size_t beacon_setting_choice_count(BeaconBrowser *browser, size_t index);
/* The choice's value, what beacon_setting_set takes. */
char *beacon_setting_choice(BeaconBrowser *browser, size_t index, size_t choice);
/* What the choice reads as in a popup: its label, or its value when it has none. */
char *beacon_setting_choice_label(BeaconBrowser *browser, size_t index, size_t choice);
/* What picking the choice does, or NULL. */
char *beacon_setting_choice_description(BeaconBrowser *browser, size_t index, size_t choice);
/* Bounds for an integer setting, or false when it is not range-constrained. */
bool beacon_setting_range(BeaconBrowser *browser, size_t index, int64_t *lo, int64_t *hi);
/* Bounds for a float setting, or false when it is not range-constrained. */
bool beacon_setting_float_range(BeaconBrowser *browser, size_t index, double *lo, double *hi);

/* Write a value, typed by the key's own schema: "true", "8080", "left", and for a size a
 * unit as well ("10 MiB", "1gb"). False when the key is unknown, the value is outside its
 * constraint, the engine cannot use it (a dns.* value), or the store refused it -- put the
 * editor back rather than assume it landed.
 * Writing the default removes the override, so the profile only ever holds real changes.
 *
 * Some settings are read once (beacon_setting_needs_restart), so a write to them only
 * takes effect after a restart. That is the engine's behaviour, not this call's. */
bool beacon_setting_set(BeaconBrowser *browser, const char *key, const char *value);
/* Put a key back to its default, which means forgetting the override entirely. */
bool beacon_setting_reset(BeaconBrowser *browser, const char *key);

/* Why to grey the setting out: the chosen DNS mode does not use it. NULL when it is used.
 * Keep its value readable: it is in force again once the mode is. */
char *beacon_setting_unused(BeaconBrowser *browser, size_t index);
/* What the engine says is wrong with `text` as the value of `key`, to show while it is
 * typed, or NULL. Only the dns.* settings have such a check, and it does not cover the
 * constraint: beacon_setting_set decides. */
char *beacon_setting_problem(BeaconBrowser *browser, const char *key, const char *text);

/* DNS providers to offer with a setting. 0 for every setting but the DNS mode, and for that
 * one too while the mode takes no provider. They are numbered from 0, in alphabetical
 * order. */
size_t beacon_setting_provider_count(BeaconBrowser *browser, size_t index);
char *beacon_dns_provider_name(BeaconBrowser *browser, size_t provider);
/* What someone choosing it should know about its answers. */
char *beacon_dns_provider_about(BeaconBrowser *browser, size_t provider);
/* The address of its privacy policy, for a link. */
char *beacon_dns_provider_privacy_policy(BeaconBrowser *browser, size_t provider);
/* Whether the chosen mode asks this provider. False for all of them while no server is set,
 * or one of the user's own; beacon_dns_server_is_custom tells those apart. */
bool beacon_dns_provider_is_used(BeaconBrowser *browser, size_t provider);
bool beacon_dns_server_is_custom(BeaconBrowser *browser);
/* Point DNS at a provider: its server for both modes that take one, and its addresses. Take
 * a new snapshot after it. False when there is no such provider, the chosen mode takes
 * none, or the store refused a value. */
bool beacon_dns_provider_use(BeaconBrowser *browser, size_t provider);

/* The page a new tab opens on (useragent.general.homepage, or gosub://home). Ask rather
 * than hard-coding it, so the setting means the same thing in every frontend. Free with
 * beacon_string_free. */
char *beacon_homepage(BeaconBrowser *browser);

/* ── downloads ─────────────────────────────────────────────────────────────── */

typedef enum {
    BEACON_DOWNLOAD_RUNNING = 0,
    BEACON_DOWNLOAD_FINISHED = 1,
    BEACON_DOWNLOAD_FAILED = 2,
    BEACON_DOWNLOAD_CANCELLED = 3
} BeaconDownloadState;

/* A BEACON_DOWNLOAD_OFFERED event carries a suggested filename in `text` and an offer id
 * in `number`. Answer it with accept or reject — the id is what keeps the answer attached
 * to the right offer when a save panel is up and a second download arrives.
 *
 * You choose the path, because where a file belongs is a platform question: on macOS run
 * an NSSavePanel. beacon_download_accept returns a download id to track it with, or 0. */
char *beacon_download_offer_url(BeaconBrowser *browser, uint64_t offer);
uint64_t beacon_download_accept(BeaconBrowser *browser, uint64_t offer, const char *path);
void beacon_download_reject(BeaconBrowser *browser, uint64_t offer);
/* Download `url` from `tab` into `path` without loading it first: a link's Save As.
 * Returns a download id, or 0. */
uint64_t beacon_download_url(BeaconBrowser *browser, uint64_t tab, const char *url, const char *path);

/* Questions a failed load asks the user: BEACON_CERTIFICATE_CHANGED, BEACON_IDENTITY_ASKED
 * and BEACON_IDENTITY_REFUSED carry an id in `number`. A tab has at most one open; a newer
 * one, loading another page in the tab, going back or forward, or closing the tab drops it. What is trusted or made is what was asked about, so
 * the answer names only the id.
 *
 * beacon_question_url is the page it was asked on, which is also the place an identity is
 * for: it goes to that host and port and the paths at or below it. Free with
 * beacon_string_free; NULL for an unknown id. beacon_certificate_trust and
 * beacon_identity_make store the answer and load the page again, and say whether they
 * did. The identity's `name` is what the server sees; ask the user for it.
 * beacon_identity_forget answers BEACON_IDENTITY_REFUSED only. A call for the wrong kind
 * returns false and leaves the question open. */
char *beacon_question_url(BeaconBrowser *browser, uint64_t question);
bool beacon_certificate_trust(BeaconBrowser *browser, uint64_t question);
bool beacon_identity_make(BeaconBrowser *browser, uint64_t question, const char *name);
bool beacon_identity_forget(BeaconBrowser *browser, uint64_t question);
void beacon_question_dismiss(BeaconBrowser *browser, uint64_t question);

/* ── the DNS question ──────────────────────────────────────────────────────────
 *
 * With dns.remote.fallback set to "ask", the user is asked before the system's DNS looks a
 * name up while the DoH or DoT server cannot be used. One question at a time, for the whole
 * browser and not for a tab: show it above the page in each of its windows, and let browsing
 * go on. BEACON_DNS_QUESTION_CHANGED says when to read it again; a window that opens later
 * reads it once itself.
 */

typedef enum {
    BEACON_DNS_DENY = 0,
    BEACON_DNS_ALLOW_NAME = 1, /* only the name asked about; another name asks again */
    BEACON_DNS_ALLOW_ALL = 2,  /* every name, until the server can be used again */
    BEACON_DNS_CLOSE = 3       /* closed without a choice; counts as a no */
} BeaconDnsChoice;

/* Turn the question on. Only when your shell shows it: without this "ask" acts as "off".
 * Call it before the first tab. */
void beacon_enable_dns_question(BeaconBrowser *browser);
/* The id of the question that is out, or 0. */
uint64_t beacon_dns_question(BeaconBrowser *browser);
/* Its texts. Free with beacon_string_free; NULL when none is out. */
char *beacon_dns_question_heading(BeaconBrowser *browser);
char *beacon_dns_question_text(BeaconBrowser *browser);
/* Whether to show it as a warning: the server's certificate was rejected. */
bool beacon_dns_question_is_warning(BeaconBrowser *browser);
/* What the button for `choice` says; for BEACON_DNS_CLOSE, the tooltip of a close button.
 * Free with beacon_string_free; NULL when it is no choice. */
char *beacon_dns_choice_label(BeaconBrowser *browser, BeaconDnsChoice choice);
/* Answer `question`; an allow loads the pages that wait for it again. False when nothing was
 * answered: that question is no longer out, `choice` is none, or an allow came within half a
 * second of the question, which a double click on the one before does. Read the question
 * again after it. */
bool beacon_dns_question_answer(BeaconBrowser *browser, uint64_t question, BeaconDnsChoice choice);

size_t beacon_download_count(BeaconBrowser *browser);
uint64_t beacon_download_at(BeaconBrowser *browser, size_t index);
char *beacon_download_filename(BeaconBrowser *browser, uint64_t id);
char *beacon_download_path(BeaconBrowser *browser, uint64_t id);
/* 0..1, or -1 when the server sent no length — show bytes received instead of a bar. */
double beacon_download_progress(BeaconBrowser *browser, uint64_t id);
uint64_t beacon_download_received(BeaconBrowser *browser, uint64_t id);
BeaconDownloadState beacon_download_state(BeaconBrowser *browser, uint64_t id);
/* Hand a finished download to the desktop's default application. */
void beacon_download_open(BeaconBrowser *browser, uint64_t id);

/* ── events ────────────────────────────────────────────────────────────────── */

/* Writes up to `max` events into `out` and returns how many. Call it until it returns 0,
 * from your run loop. Text in the events is invalidated by the next call. */
size_t beacon_poll_events(BeaconBrowser *browser, BeaconEvent *out, size_t max);

/* ── the page, two ways ────────────────────────────────────────────────────────
 *
 * A native chrome should attach a view: the page is drawn straight into it on the GPU,
 * with no copy. Everything else -- tests, screenshots, thumbnails -- takes the frame,
 * which is pixels in memory and works everywhere.
 */

/* Draw this tab into a view you own and lay out yourself: an NSView*. Beacon fills it; you
 * position it among your tab bar and toolbar like any other subview. Sizes are in device
 * pixels.
 *
 * macOS only: everywhere else, Windows included, this returns false. It also returns false
 * if the view cannot be wrapped -- fall back to beacon_acquire_frame if it does.
 *
 * The view must outlive the attachment: call beacon_detach_view before destroying it. */
bool beacon_attach_view(BeaconBrowser *browser, BeaconTabId tab, void *view, uint32_t width, uint32_t height);
void beacon_detach_view(BeaconBrowser *browser, BeaconTabId tab);
/* Tell Beacon the view resized, in device pixels. */
void beacon_resize_view(BeaconBrowser *browser, BeaconTabId tab, uint32_t width, uint32_t height);
/* Draw the latest frame into the attached view. Call on BEACON_REDRAW, from your own draw
 * cycle. False if no view is attached or nothing has rendered yet. */
bool beacon_draw_view(BeaconBrowser *browser, BeaconTabId tab);

/* Lends you the tab's latest frame as pixels. false when nothing has rendered yet, which is
 * normal for the first moments after opening a tab. Pair every true with a release.
 *
 * Where the page is rendered on the GPU this copies it back off the card, which is slow on
 * purpose: if you are drawing a window, attach a view instead. */
bool beacon_acquire_frame(BeaconBrowser *browser, BeaconTabId tab, BeaconFrame *out);
void beacon_release_frame(BeaconBrowser *browser, BeaconTabId tab);

#ifdef __cplusplus
} /* extern "C" */
#endif

#endif /* BEACON_H */
