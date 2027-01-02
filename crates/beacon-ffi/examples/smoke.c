/*
 * The first consumer of the Beacon C ABI — deliberately in C, and deliberately headless.
 *
 * If the boundary is wrong, finding out here costs a compile. Finding out through Xcode
 * costs an afternoon. So before anyone writes Swift, this drives the ABI the way a real
 * shell would and checks what came back:
 *
 *   1. a page loads and composites
 *   2. tabs open, close, and the last one refuses to close
 *   3. back and forward walk real session history
 *   4. scrolling changes what is drawn
 *   5. zoom, pinning, reordering and reopening behave
 *   6. bookmarks round-trip, and downloads answer the right offer
 *   7. the DNS question comes, goes and takes one answer
 *
 *   make -C crates/beacon-ffi run
 *
 * Test pages are written to /tmp and loaded over file://, so the run is deterministic and
 * needs no network. Exits non-zero if any check fails.
 */

/* nanosleep is POSIX, and -std=c11 alone does not expose it on glibc. Not on Darwin
 * though: there this macro sets __DARWIN_C_LEVEL and *narrows* what the headers declare,
 * so asking for it can hide more than it reveals. macOS exposes nanosleep by default. */
#if !defined(__APPLE__)
#define _POSIX_C_SOURCE 199309L
#endif

#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <time.h>

#include "beacon.h"

static int failures = 0;

#define CHECK(cond, ...)                          \
    do {                                          \
        if (cond) {                               \
            printf("  ok    ");                   \
        } else {                                  \
            printf("  FAIL  ");                   \
            failures++;                           \
        }                                         \
        printf(__VA_ARGS__);                      \
        printf("\n");                             \
    } while (0)

static void sleep_ms(long ms) {
    struct timespec t = {.tv_sec = ms / 1000, .tv_nsec = (ms % 1000) * 1000 * 1000};
    nanosleep(&t, NULL);
}

/* Drain the event queue the way a shell's run loop would. Events are dropped on the floor
 * here; the checks below read state back through the query functions instead, which is
 * also the discipline the ABI asks of a real shell. */
static void pump(BeaconBrowser *browser) {
    BeaconEvent events[64];
    while (beacon_poll_events(browser, events, 64) > 0) {
        /* keep draining */
    }
}

/* Pump until the tab stops loading, or the budget runs out. */
static int settle(BeaconBrowser *browser, BeaconTabId tab, int budget_ms) {
    for (int waited = 0; waited < budget_ms; waited += 50) {
        pump(browser);
        if (!beacon_tab_is_loading(browser, tab)) {
            /* One more slice: the frame usually lands just after loading clears. */
            sleep_ms(100);
            pump(browser);
            return 1;
        }
        sleep_ms(50);
    }
    return 0;
}

/* Pump until a frame exists, or the budget runs out. Loading clearing and the first
 * composite are separate events, and on a local file they can be far enough apart to
 * matter. */
static int wait_for_frame(BeaconBrowser *browser, BeaconTabId tab, int budget_ms);

/* FNV-1a over the frame, so two renders can be compared without keeping both. Returns 0
 * when nothing has been composited yet. */
static unsigned long long frame_digest(BeaconBrowser *browser, BeaconTabId tab) {
    BeaconFrame frame;
    if (!beacon_acquire_frame(browser, tab, &frame)) {
        return 0;
    }
    unsigned long long hash = 1469598103934665603ULL;
    for (uint32_t y = 0; y < frame.height; y++) {
        const uint8_t *row = frame.pixels + (size_t)y * frame.stride;
        for (uint32_t x = 0; x < frame.width * 4; x++) {
            hash = (hash ^ row[x]) * 1099511628211ULL;
        }
    }
    beacon_release_frame(browser, tab);
    return hash;
}

/* BGRA premultiplied -> binary PPM, so a run can be eyeballed with any image viewer. */
static int write_ppm(const char *path, BeaconBrowser *browser, BeaconTabId tab) {
    BeaconFrame frame;
    if (!beacon_acquire_frame(browser, tab, &frame)) {
        return 0;
    }
    FILE *f = fopen(path, "wb");
    if (!f) {
        beacon_release_frame(browser, tab);
        return 0;
    }
    fprintf(f, "P6\n%u %u\n255\n", frame.width, frame.height);
    for (uint32_t y = 0; y < frame.height; y++) {
        const uint8_t *row = frame.pixels + (size_t)y * frame.stride;
        for (uint32_t x = 0; x < frame.width; x++) {
            const uint8_t *px = row + (size_t)x * 4;
            fputc(px[2], f); /* BGRA in memory, RGB on disk */
            fputc(px[1], f);
            fputc(px[0], f);
        }
    }
    fclose(f);
    beacon_release_frame(browser, tab);
    return 1;
}

/* Deterministic local pages, so the run does not depend on the network or on anyone
 * else's markup staying still. */
static int write_page(const char *path, const char *body) {
    FILE *f = fopen(path, "w");
    if (!f) {
        return 0;
    }
    fprintf(f, "<!doctype html><html><head><meta charset=\"utf-8\"><title>%s</title></head><body>%s</body></html>\n", path, body);
    fclose(f);
    return 1;
}

/* A page whose only content is one big link at a known place, so a hit test has something
 * unambiguous to land on. */
static int write_link_page(const char *path, const char *target) {
    FILE *f = fopen(path, "w");
    if (!f) {
        return 0;
    }
    fprintf(f,
            "<!doctype html><html><head><meta charset=\"utf-8\"><title>link</title></head>"
            "<body style=\"margin:0\"><a href=\"%s\" style=\"display:block;width:600px;height:400px;"
            "background:#3355aa\">follow me</a></body></html>\n",
            target);
    fclose(f);
    return 1;
}

/* A page tall enough that scrolling has somewhere to go, striped so each screenful looks
 * different from the last. */
static int write_tall_page(const char *path) {
    FILE *f = fopen(path, "w");
    if (!f) {
        return 0;
    }
    fprintf(f, "<!doctype html><html><head><meta charset=\"utf-8\"><title>tall</title></head><body style=\"margin:0\">");
    for (int i = 0; i < 40; i++) {
        fprintf(f, "<div style=\"height:200px;background:%s\"><h1>block %d</h1></div>", (i % 2) ? "#3355aa" : "#ddeeff", i);
    }
    fprintf(f, "</body></html>\n");
    fclose(f);
    return 1;
}

static int wait_for_frame(BeaconBrowser *browser, BeaconTabId tab, int budget_ms) {
    for (int waited = 0; waited < budget_ms; waited += 100) {
        pump(browser);
        if (frame_digest(browser, tab) != 0) {
            return 1;
        }
        sleep_ms(100);
    }
    return 0;
}

/* Pump until an event of `kind` arrives, or the budget runs out. */
static int wait_for_event(BeaconBrowser *browser, BeaconEventKind kind, int budget_ms) {
    BeaconEvent events[64];
    for (int waited = 0; waited < budget_ms; waited += 50) {
        size_t n;
        while ((n = beacon_poll_events(browser, events, 64)) > 0) {
            for (size_t i = 0; i < n; i++) {
                if (events[i].kind == kind) {
                    return 1;
                }
            }
        }
        sleep_ms(50);
    }
    return 0;
}

/* Pump until the answer to hit test `token` arrives, or the budget runs out. The answer is
 * asynchronous -- the engine reads its layout tree on its own thread -- so this is the
 * shape a real shell's run loop has too, minus the run loop. */
static int wait_for_hit(BeaconBrowser *browser, uint64_t token, int budget_ms) {
    BeaconEvent events[64];
    for (int waited = 0; waited < budget_ms; waited += 50) {
        size_t n;
        while ((n = beacon_poll_events(browser, events, 64)) > 0) {
            for (size_t i = 0; i < n; i++) {
                if (events[i].kind == BEACON_HIT_TEST && (uint64_t)events[i].number == token) {
                    return 1;
                }
            }
        }
        sleep_ms(50);
    }
    return 0;
}

/* Pump until the DNS question out is `asked` (any when it is 1, none when 0), or the budget
 * runs out. */
static int wait_for_dns_question(BeaconBrowser *browser, int asked, int budget_ms) {
    for (int waited = 0; waited < budget_ms; waited += 50) {
        pump(browser);
        if ((beacon_dns_question(browser) != 0) == asked) {
            return 1;
        }
        sleep_ms(50);
    }
    return 0;
}

int main(void) {
    const char *page_a = "/tmp/beacon-ffi-a.html";
    const char *page_b = "/tmp/beacon-ffi-b.html";
    const char *page_tall = "/tmp/beacon-ffi-tall.html";
    const char *page_link = "/tmp/beacon-ffi-link.html";
    char url_a[256], url_b[256], url_tall[256], url_link[256];

    if (!write_page(page_a, "<h1>Page A</h1><p>first</p>") || !write_page(page_b, "<h1>Page B</h1><p>second</p>") ||
        !write_tall_page(page_tall)) {
        fprintf(stderr, "could not write test pages to /tmp\n");
        return 1;
    }
    snprintf(url_a, sizeof url_a, "file://%s", page_a);
    snprintf(url_b, sizeof url_b, "file://%s", page_b);
    snprintf(url_tall, sizeof url_tall, "file://%s", page_tall);
    snprintf(url_link, sizeof url_link, "file://%s", page_link);
    if (!write_link_page(page_link, url_b)) {
        fprintf(stderr, "could not write test pages to /tmp\n");
        return 1;
    }

    /* A file is no profile folder: refused, and the process is still free to pick another. */
    BeaconConfig broken = {.user_data_dir = page_a, .private_mode = false};
    CHECK(beacon_new(&broken) == NULL, "a profile folder that cannot be opened is refused");
    char *reason = beacon_last_error();
    char *detail = beacon_last_error_detail();
    CHECK(reason != NULL && reason[0] != '\0', "a failed start says why: %s", reason ? reason : "(null)");
    CHECK(detail != NULL && strstr(detail, page_a) != NULL, "and keeps the error behind it: %s", detail ? detail : "(null)");
    beacon_string_free(reason);
    beacon_string_free(detail);

    BeaconConfig config = {.user_data_dir = "/tmp/beacon-ffi-profile", .private_mode = false};
    BeaconBrowser *browser = beacon_new(&config);
    if (!browser) {
        char *why = beacon_last_error_detail();
        fprintf(stderr, "beacon_new failed: %s\n", why ? why : "(no reason)");
        beacon_string_free(why);
        return 1;
    }
    CHECK(beacon_last_error() == NULL, "a start that worked leaves no error behind");

    CHECK(!beacon_is_private(browser), "a browser made without private_mode is not private");
    BeaconConfig other = {.user_data_dir = "/tmp/beacon-ffi-other-profile", .private_mode = false};
    CHECK(beacon_new(&other) == NULL, "a second browser naming another profile folder is refused");
    BeaconConfig respelled = {.user_data_dir = "/tmp/../tmp/beacon-ffi-profile", .private_mode = true};
    BeaconBrowser *same = beacon_new(&respelled);
    CHECK(same != NULL, "and one naming the same folder another way is not");
    if (same) {
        beacon_free(same);
    }

    /* ── 1. a page loads and composites ────────────────────────────────── */
    printf("\nloading and rendering\n");
    BeaconTabId tab = beacon_open_tab(browser, url_a);
    CHECK(tab != 0, "opening a tab returns a handle");
    beacon_set_viewport(browser, tab, 1024, 768, 1.0f);
    CHECK(settle(browser, tab, 15000), "the page finishes loading");

    char *url = beacon_tab_url(browser, tab);
    CHECK(url && strstr(url, "beacon-ffi-a.html") != NULL, "the tab reports the URL it loaded (%s)", url ? url : "null");
    beacon_string_free(url);

    CHECK(wait_for_frame(browser, tab, 10000), "a frame was composited");
    CHECK(write_ppm("/tmp/beacon-ffi.ppm", browser, tab), "the frame writes out as /tmp/beacon-ffi.ppm");

    /* ── 2. tabs open, close, and the last one holds ───────────────────── */
    printf("\nopening and closing tabs\n");
    BeaconTabId second = beacon_open_tab(browser, url_b);
    BeaconTabId third = beacon_open_tab(browser, url_b);
    pump(browser);
    CHECK(second != 0 && third != 0 && second != third, "each tab gets a distinct handle");
    CHECK(beacon_tab_count(browser) == 3, "three tabs are open (got %zu)", beacon_tab_count(browser));

    /* The strip order should hold the tabs we opened, in order. */
    CHECK(beacon_tab_at(browser, 0) == tab, "the first tab is at index 0");
    CHECK(beacon_tab_at(browser, 2) == third, "the third tab is at index 2");
    CHECK(beacon_tab_at(browser, 99) == 0, "an out-of-range index returns 0 rather than a stale handle");

    beacon_close_tab(browser, third);
    pump(browser);
    CHECK(beacon_tab_count(browser) == 2, "closing a tab leaves two (got %zu)", beacon_tab_count(browser));
    CHECK(beacon_tab_title(browser, third) == NULL, "the closed tab's handle no longer resolves");

    /* At useragent.tab.max_opened a new tab is refused, and so is reopening a closed one,
     * which stays on the closed list for later. */
    CHECK(beacon_setting_set(browser, "useragent.tab.max_opened", "2"), "the tab limit can be set");
    CHECK(beacon_open_tab(browser, url_b) == 0, "at the tab limit a new tab is refused");
    CHECK(beacon_reopen_closed_tab(browser) == 0, "and so is reopening a closed one");
    CHECK(beacon_tab_count(browser) == 2, "still two tabs (got %zu)", beacon_tab_count(browser));
    CHECK(beacon_setting_set(browser, "useragent.tab.max_opened", "-1"), "the tab limit can be lifted");
    BeaconTabId refused = beacon_reopen_closed_tab(browser);
    CHECK(refused != 0, "the refused tab is still there to reopen");
    beacon_close_tab(browser, refused);
    pump(browser);

    beacon_close_tab(browser, second);
    pump(browser);
    CHECK(beacon_tab_count(browser) == 1, "closing another leaves one");
    beacon_close_tab(browser, tab);
    pump(browser);
    CHECK(beacon_tab_count(browser) == 1, "the last tab refuses to close");

    /* ── 3. back and forward walk real history ─────────────────────────── */
    printf("\nsession history\n");
    beacon_activate_tab(browser, tab);
    CHECK(beacon_active_tab(browser) == tab, "the activated tab reports as active");
    CHECK(!beacon_tab_can_go_back(browser, tab), "a tab with one entry cannot go back");

    beacon_navigate(browser, tab, url_b);
    CHECK(settle(browser, tab, 15000), "the second page loads");
    CHECK(beacon_tab_can_go_back(browser, tab), "after a second page, back becomes available");

    beacon_back(browser);
    CHECK(settle(browser, tab, 15000), "going back settles");
    url = beacon_tab_url(browser, tab);
    CHECK(url && strstr(url, "beacon-ffi-a.html") != NULL, "back lands on the first page (%s)", url ? url : "null");
    beacon_string_free(url);
    CHECK(beacon_tab_can_go_forward(browser, tab), "forward is now available");

    beacon_forward(browser);
    CHECK(settle(browser, tab, 15000), "going forward settles");
    url = beacon_tab_url(browser, tab);
    CHECK(url && strstr(url, "beacon-ffi-b.html") != NULL, "forward returns to the second page (%s)", url ? url : "null");
    beacon_string_free(url);

    /* typed text: words are a search, an address stays one. The profile is kept between
     * runs, so the engine is chosen here rather than assumed. */
    CHECK(beacon_setting_set(browser, "useragent.search.engine", "duckduckgo"), "the search engine can be set");
    char *typed = beacon_resolve_typed(browser, "rust lang");
    CHECK(typed && strcmp(typed, "https://html.duckduckgo.com/html/?q=rust+lang") == 0, "words typed are a search (%s)",
          typed ? typed : "null");
    beacon_string_free(typed);
    typed = beacon_resolve_typed(browser, "example.com");
    CHECK(typed && strcmp(typed, "https://example.com/") == 0, "an address typed stays an address (%s)",
          typed ? typed : "null");
    beacon_string_free(typed);

    /* ── 4. scrolling changes what is drawn ────────────────────────────── */
    printf("\nscrolling\n");
    beacon_navigate(browser, tab, url_tall);
    CHECK(settle(browser, tab, 15000), "the tall page loads");
    CHECK(wait_for_frame(browser, tab, 10000), "the top of the page composites");
    unsigned long long top = frame_digest(browser, tab);

    /* Several notches, then let the engine re-render. */
    for (int i = 0; i < 12; i++) {
        beacon_scroll(browser, tab, 0.0f, 120.0f, false);
        sleep_ms(40);
        pump(browser);
    }
    sleep_ms(700);
    pump(browser);

    unsigned long long scrolled = frame_digest(browser, tab);
    CHECK(scrolled != 0, "a frame is still available after scrolling");
    CHECK(scrolled != top, "scrolling changes what is drawn");
    write_ppm("/tmp/beacon-ffi-scrolled.ppm", browser, tab);

    /* ── 5. zoom, pinning, reordering, reopening ───────────────────────── */
    printf("\nchrome state\n");
    CHECK(beacon_zoom(browser, tab) == 1.0f, "a fresh tab is at 100%%");
    beacon_set_zoom(browser, tab, 1.5f);
    CHECK(beacon_zoom(browser, tab) == 1.5f, "zoom is remembered");
    beacon_set_zoom(browser, tab, 99.0f);
    CHECK(beacon_zoom(browser, tab) == 5.0f, "zoom clamps at 500%% rather than accepting nonsense");
    beacon_set_zoom(browser, tab, 1.0f);
    sleep_ms(400);
    pump(browser);
    CHECK(frame_digest(browser, tab) != 0, "the page still renders after zooming back out");

    CHECK(!beacon_tab_is_pinned(browser, tab), "tabs start unpinned");
    beacon_set_tab_pinned(browser, tab, true);
    CHECK(beacon_tab_is_pinned(browser, tab), "a tab can be pinned");
    beacon_set_tab_pinned(browser, tab, false);
    CHECK(!beacon_tab_is_pinned(browser, tab), "and unpinned again");

    /* Reordering needs somewhere to move to. */
    BeaconTabId extra = beacon_open_tab(browser, url_a);
    pump(browser);
    CHECK(beacon_tab_at(browser, 1) == extra, "the new tab lands at index 1");
    beacon_move_tab(browser, extra, 0);
    CHECK(beacon_tab_at(browser, 0) == extra, "moving a tab to index 0 puts it first");

    beacon_close_tab(browser, extra);
    pump(browser);
    CHECK(beacon_tab_count(browser) == 1, "closing it leaves one tab");
    BeaconTabId reopened = beacon_reopen_closed_tab(browser);
    pump(browser);
    CHECK(reopened != 0 && beacon_tab_count(browser) == 2, "the closed tab comes back");
    beacon_close_tab(browser, reopened);
    pump(browser);

    /* Deliberately not asserting that the stack is now empty: section 2 closed tabs too,
     * and reopen is supposed to keep walking back through those. */

    /* Keyboard: the engine may or may not do anything visible with these on a static page,
     * but the ABI must survive them and the tab must keep rendering. */
    beacon_key_down(browser, tab, "a", "KeyA", 0);
    beacon_key_up(browser, tab, "a", "KeyA", 0);
    beacon_key_down(browser, tab, "Enter", NULL, BEACON_MOD_SHIFT);
    beacon_key_up(browser, tab, "Enter", NULL, BEACON_MOD_SHIFT);
    beacon_text_input(browser, tab, "hello");
    sleep_ms(300);
    pump(browser);
    CHECK(frame_digest(browser, tab) != 0, "the tab survives keyboard input");

    /* ── 5b. pickers ───────────────────────────────────────────────────── */
    printf("\npickers\n");
    const char *page_picker = "/tmp/beacon-ffi-picker.html";
    char url_picker[256];
    snprintf(url_picker, sizeof url_picker, "file://%s", page_picker);
    CHECK(write_page(page_picker,
                     "<input type=\"color\" value=\"#0066CC\" style=\"position:absolute;left:100px;top:50px;"
                     "width:44px;height:21px;margin:0;border:0;padding:0\">"
                     "<input type=\"date\" value=\"2026-09-15\" min=\"2026-01-01\" step=\"7\" style=\"position:absolute;"
                     "left:100px;top:150px;width:160px;height:24px;margin:0;border:0;padding:0\">"),
          "the picker page is written");
    BeaconTabId picker_tab = beacon_open_tab(browser, url_picker);
    beacon_set_viewport(browser, picker_tab, 1024, 768, 1.0f);
    CHECK(settle(browser, picker_tab, 15000), "the picker page finishes loading");
    CHECK(wait_for_frame(browser, picker_tab, 10000), "and renders");
    BeaconRect anchor = {0};
    CHECK(!beacon_picker_anchor(browser, &anchor), "no picker has been asked for yet");

    /* Click each control and keep what its event says: the text is borrowed only until the
     * next poll, so it is copied out on the way past. */
    const float clicks[2][2] = {{122.0f, 60.0f}, {180.0f, 162.0f}};
    const char *expect_value[2] = {"#0066cc", "2026-09-15"};
    const double expect_kind[2] = {BEACON_PICKER_COLOR, BEACON_PICKER_DATE};
    for (int c = 0; c < 2; c++) {
        beacon_mouse_move(browser, picker_tab, clicks[c][0], clicks[c][1]);
        beacon_mouse_down(browser, picker_tab, clicks[c][0], clicks[c][1], BEACON_BUTTON_LEFT);
        beacon_mouse_up(browser, picker_tab, clicks[c][0], clicks[c][1], BEACON_BUTTON_LEFT);
        BeaconEvent events[64];
        char current[32] = "";
        double kind = -1;
        int asked = 0;
        for (int waited = 0; waited < 5000 && !asked; waited += 50) {
            size_t n;
            while ((n = beacon_poll_events(browser, events, 64)) > 0 && !asked) {
                for (size_t i = 0; i < n; i++) {
                    if (events[i].kind == BEACON_PICKER && events[i].tab == picker_tab) {
                        asked = 1;
                        kind = events[i].number;
                        if (events[i].text) {
                            snprintf(current, sizeof current, "%s", events[i].text);
                        }
                    }
                }
            }
            sleep_ms(50);
        }
        CHECK(asked, "clicking control %d asks the shell for its picker", c);
        CHECK(kind == expect_kind[c], "the event says which kind (%g)", kind);
        CHECK(strcmp(current, expect_value[c]) == 0, "the event carries the sanitised current value (%s)", current);
        CHECK(beacon_picker_anchor(browser, &anchor), "the anchor is readable after the event");
        CHECK(anchor.x == 100.0f && anchor.y == (c == 0 ? 50.0f : 150.0f), "the anchor is the control's box (%.0f,%.0f)",
              anchor.x, anchor.y);
        char *min = beacon_picker_min(browser);
        char *max = beacon_picker_max(browser);
        char *step = beacon_picker_step(browser);
        if (c == 0) {
            CHECK(min == NULL && max == NULL && step == NULL, "a colour input has no bounds");
        } else {
            CHECK(min && strcmp(min, "2026-01-01") == 0, "min comes through as written (%s)", min ? min : "null");
            CHECK(max == NULL, "an absent max is NULL");
            CHECK(step && strcmp(step, "7") == 0, "step comes through as written (%s)", step ? step : "null");
        }
        beacon_string_free(min);
        beacon_string_free(max);
        beacon_string_free(step);
        beacon_picker_set(browser, picker_tab, c == 0 ? "rebeccapurple" : "2026-10-01");
        beacon_picker_close(browser, picker_tab);
        CHECK(!beacon_picker_anchor(browser, &anchor), "closing the picker clears its details");
    }
    beacon_picker_set(browser, picker_tab, "#123456"); /* dropped, not a crash */
    sleep_ms(300);
    pump(browser);
    CHECK(frame_digest(browser, picker_tab) != 0, "the tab still renders after the picker traffic");
    beacon_close_tab(browser, picker_tab);
    pump(browser);

    /* ── 5c. form validation ───────────────────────────────────────────── */
    printf("\nform validation\n");
    const char *page_form = "/tmp/beacon-ffi-form.html";
    char url_form[256];
    snprintf(url_form, sizeof url_form, "file://%s", page_form);
    CHECK(write_page(page_form,
                     "<form action=\"/sent\"><input name=\"q\" required style=\"position:absolute;left:100px;"
                     "top:50px;width:160px;height:24px;margin:0;border:0;padding:0\">"
                     "<button style=\"position:absolute;left:100px;top:150px;width:80px;height:24px;margin:0;"
                     "border:0;padding:0\">go</button></form>"),
          "the form page is written");
    BeaconTabId form_tab = beacon_open_tab(browser, url_form);
    beacon_set_viewport(browser, form_tab, 1024, 768, 1.0f);
    CHECK(settle(browser, form_tab, 15000), "the form page finishes loading");
    CHECK(wait_for_frame(browser, form_tab, 10000), "and renders");
    BeaconRect invalid = {0};
    CHECK(!beacon_form_invalid_anchor(browser, &invalid), "no submit has been stopped yet");
    beacon_mouse_move(browser, form_tab, 140.0f, 162.0f);
    beacon_mouse_down(browser, form_tab, 140.0f, 162.0f, BEACON_BUTTON_LEFT);
    beacon_mouse_up(browser, form_tab, 140.0f, 162.0f, BEACON_BUTTON_LEFT);
    {
        BeaconEvent events[64];
        char why[128] = "";
        int stopped = 0;
        for (int waited = 0; waited < 5000 && !stopped; waited += 50) {
            size_t n;
            while ((n = beacon_poll_events(browser, events, 64)) > 0 && !stopped) {
                for (size_t i = 0; i < n; i++) {
                    if (events[i].kind == BEACON_FORM_INVALID && events[i].tab == form_tab) {
                        stopped = 1;
                        if (events[i].text) {
                            snprintf(why, sizeof why, "%s", events[i].text);
                        }
                    }
                }
            }
            sleep_ms(50);
        }
        CHECK(stopped, "submitting with the required field empty is stopped");
        CHECK(strcmp(why, "Please fill out this field.") == 0, "the event says why (%s)", why);
        CHECK(beacon_form_invalid_anchor(browser, &invalid), "the anchor is readable after the event");
        CHECK(invalid.x == 100.0f && invalid.y == 50.0f && invalid.height == 24.0f,
              "the anchor is the empty field's box (%.0f,%.0f %.0fx%.0f)", invalid.x, invalid.y, invalid.width,
              invalid.height);
    }
    beacon_close_tab(browser, form_tab);
    pump(browser);

    /* ── 6. bookmarks and downloads ────────────────────────────────────── */
    printf("\nbookmarks and downloads\n");
    CHECK(!beacon_tab_is_bookmarked(browser, tab), "a page starts unbookmarked");
    CHECK(beacon_toggle_bookmark(browser, tab), "bookmarking reports it is now on");
    CHECK(beacon_tab_is_bookmarked(browser, tab), "and the page reads back as bookmarked");
    CHECK(beacon_bookmark_count(browser) >= 1, "it appears in the bookmark list");

    /* Scan rather than assume index 0: a fresh profile is seeded with bookmarks of its
     * own, and the new one is appended after them. */
    int found = 0;
    for (size_t i = 0; i < beacon_bookmark_count(browser); i++) {
        char *url_i = beacon_bookmark_url(browser, i);
        if (url_i && strstr(url_i, "beacon-ffi") != NULL) {
            found = 1;
        }
        beacon_string_free(url_i);
    }
    CHECK(found, "the bookmarked page is in the list");
    CHECK(beacon_bookmark_url(browser, 999) == NULL, "an out-of-range bookmark is NULL, not a stale pointer");

    CHECK(!beacon_toggle_bookmark(browser, tab), "toggling again reports it is off");
    CHECK(!beacon_tab_is_bookmarked(browser, tab), "and it is gone");

    /* Internal pages are not bookmarkable, whatever the shell asks. */
    BeaconTabId internal = beacon_open_tab(browser, "gosub://home");
    settle(browser, internal, 10000);
    CHECK(!beacon_toggle_bookmark(browser, internal), "gosub:// pages refuse to be bookmarked");
    beacon_close_tab(browser, internal);
    pump(browser);

    /* History.
     *
     * The pages this test loads are file:// URLs, and the engine records a visit only for
     * http and https — internal pages and local files are deliberately not "places"
     * (worker.rs, on navigation finished). So this run cannot produce a positive hit
     * without a network, and the checks below cover the ABI's discipline instead: what an
     * empty query means, that a miss clears the previous result rather than leaving it
     * readable, and that rows are NULL out of range. The happy path is exercised by the
     * shell against a real profile. */
    CHECK(beacon_history_search(browser, "", 8) == 0, "an empty query matches nothing, not everything");
    CHECK(beacon_history_url(browser, 0) == NULL, "an empty query leaves no rows");

    size_t hits = beacon_history_search(browser, "example", 8);
    /* Whatever a profile happens to hold, count and rows must agree with each other. */
    if (hits > 0) {
        char *hit = beacon_history_url(browser, 0);
        CHECK(hit != NULL, "a reported hit has a readable URL");
        beacon_string_free(hit);
        CHECK(beacon_history_url(browser, hits) == NULL, "one past the last hit is NULL");
    } else {
        CHECK(beacon_history_url(browser, 0) == NULL, "no hits means no readable rows");
        CHECK(1, "no history in this profile, as expected for a file:// run");
    }
    CHECK(beacon_history_url(browser, 999) == NULL, "an out-of-range history row is NULL");

    CHECK(beacon_history_search(browser, "nothing-matches-this-xyzzy", 8) == 0, "a query with no matches returns 0");
    CHECK(beacon_history_url(browser, 0) == NULL, "and a miss clears the previous result");

    /* Developer panel: logs and timings.
     *
     * The engine has been parsing and rendering throughout this run, so its timing table
     * should not be empty. The log buffer may well be — the default level is warnings, and
     * a clean run produces none — so that is checked for consistency, not for content. */
    printf("\ndeveloper panel\n");
    size_t namespaces = beacon_timing_snapshot(browser);
    CHECK(namespaces > 0, "the engine recorded timings during this run (%zu namespaces)", namespaces);

    BeaconTiming timing;
    CHECK(beacon_timing_at(browser, 0, &timing), "the first row reads back");
    CHECK(timing.count > 0 && timing.total_us > 0, "it has a real count and total");
    CHECK(timing.min_us <= timing.avg_us && timing.avg_us <= timing.max_us, "min <= avg <= max holds");
    char *ns = beacon_timing_namespace(browser, 0);
    CHECK(ns != NULL && ns[0] != '\0', "and a namespace (%s)", ns ? ns : "null");
    beacon_string_free(ns);

    /* Slowest first, so the totals must not increase down the list. */
    int ordered = 1;
    uint64_t previous = timing.total_us;
    for (size_t i = 1; i < namespaces; i++) {
        BeaconTiming row;
        if (!beacon_timing_at(browser, i, &row)) {
            ordered = 0;
            break;
        }
        if (row.total_us > previous) {
            ordered = 0;
            break;
        }
        previous = row.total_us;
    }
    CHECK(ordered, "rows are ordered slowest first");

    BeaconTiming untouched = {.count = 4242};
    CHECK(!beacon_timing_at(browser, namespaces, &untouched), "one past the last row returns false");
    CHECK(untouched.count == 4242, "and leaves the caller's struct alone");

    beacon_timing_reset(browser);
    CHECK(beacon_timing_snapshot(browser) == 0, "resetting empties the table");

    size_t lines = beacon_log_snapshot(browser, 100);
    CHECK(beacon_log_message(browser, lines) == NULL, "one past the last log line is NULL");
    if (lines > 0) {
        char *message = beacon_log_message(browser, 0);
        CHECK(message != NULL, "a reported log line is readable");
        beacon_string_free(message);
        uint32_t level = beacon_log_level(browser, 0);
        CHECK(level >= BEACON_LOG_ERROR && level <= BEACON_LOG_TRACE, "its level is in range (%u)", level);
        CHECK(beacon_log_timestamp(browser, 0) > 0, "and a timestamp");
    } else {
        CHECK(beacon_log_message(browser, 0) == NULL, "no lines means nothing readable");
        CHECK(1, "no warnings logged this run, which is the default level");
    }
    beacon_log_clear(browser);
    CHECK(beacon_log_snapshot(browser, 100) == 0, "clearing empties the log");
    beacon_log_write(BEACON_LOG_ERROR, "smoke: a line from the shell");
    size_t shell_lines = beacon_log_snapshot(browser, 100);
    int shell_found = 0;
    for (size_t i = 0; i < shell_lines && !shell_found; i++) {
        char *line = beacon_log_message(browser, i);
        shell_found = line != NULL && strstr(line, "smoke: a line from the shell") != NULL;
        beacon_string_free(line);
    }
    CHECK(shell_found, "a shell's line reaches the log");
    beacon_log_write(BEACON_LOG_ERROR, NULL);

    /* No download is in flight, so the queries must answer emptily rather than crash. */
    CHECK(beacon_download_count(browser) == 0, "no downloads yet");
    CHECK(beacon_download_at(browser, 0) == 0, "an out-of-range download id is 0");
    CHECK(beacon_download_filename(browser, 12345) == NULL, "an unknown download has no filename");
    CHECK(beacon_download_offer_url(browser, 12345) == NULL, "an unknown offer has no URL");
    CHECK(beacon_download_accept(browser, 12345, "/tmp/nope") == 0, "accepting an unknown offer returns 0");
    beacon_download_reject(browser, 12345); /* must not crash */
    CHECK(beacon_question_url(browser, 12345) == NULL, "an unknown question has no URL");
    CHECK(!beacon_certificate_trust(browser, 12345), "an unknown question trusts nothing");
    CHECK(!beacon_identity_make(browser, 12345, "Visitor"), "an unknown question makes nothing");
    CHECK(!beacon_identity_forget(browser, 12345), "an unknown question forgets nothing");
    beacon_question_dismiss(browser, 12345); /* must not crash */

    /* A tab opened from another belongs beside it, not behind everything opened since. */
    BeaconTabId neighbour = beacon_open_tab_after(browser, url_b, tab);
    CHECK(neighbour != 0, "a tab opens next to another one");
    size_t at = 0;
    for (size_t i = 0; i < beacon_tab_count(browser); i++) {
        if (beacon_tab_at(browser, i) == tab) {
            at = i;
        }
    }
    CHECK(beacon_tab_at(browser, at + 1) == neighbour, "and lands immediately to its right");
    beacon_close_tab(browser, neighbour);
    pump(browser);

    /* ── the network panel ─────────────────────────────────────────────── */
    printf("\nnetwork panel\n");
    /* Bodies are only captured while a panel is open, which is what a shell toggles with
     * its pane. Nothing was captured before this point, so this also checks that the
     * switch is what decides it rather than the request. */
    beacon_net_set_capture_bodies(browser, true);
    beacon_net_set_show_sensitive_headers(browser, true);

    size_t requests = beacon_net_snapshot(browser, 0);
    CHECK(requests > 0, "the run made requests the panel can show (%zu)", requests);

    /* Asking for one tab must actually match that tab. A panel filtered by a tab id that
     * never matches looks exactly like a panel with nothing to show, and is the one bug
     * here that would never announce itself. */
    size_t mine = beacon_net_snapshot(browser, tab);
    CHECK(mine > 0 && mine <= requests, "and %zu of them belong to this tab", mine);
    CHECK(beacon_net_snapshot(browser, 999999) == 0, "a tab that does not exist has no requests");
    beacon_net_snapshot(browser, 0);

    BeaconRequest row;
    CHECK(beacon_net_at(browser, 0, &row), "the first row reads back");
    CHECK(row.started_ms > 0, "it knows when it started");
    CHECK(row.state <= BEACON_REQUEST_CANCELLED, "its state is in range (%u)", (unsigned)row.state);
    CHECK(row.phase <= BEACON_PHASE_DONE, "its phase is in range (%u)", (unsigned)row.phase);

    char *req_url = beacon_net_url(browser, 0);
    CHECK(req_url != NULL && req_url[0] != '\0', "and a URL (%s)", req_url ? req_url : "null");
    beacon_string_free(req_url);
    char *kind = beacon_net_kind(browser, 0);
    CHECK(kind != NULL, "and a kind (%s)", kind ? kind : "null");
    beacon_string_free(kind);
    char *phase = beacon_net_phase_label(browser, 0);
    char *hint = beacon_net_phase_hint(browser, 0);
    CHECK(phase != NULL && hint != NULL, "a phase reads back with the hint that explains it (%s)", phase ? phase : "null");
    beacon_string_free(phase);
    beacon_string_free(hint);

    /* A file:// load never reached the network, so there is no method and no failure to
     * report. Both must come back NULL rather than an empty string a shell would print. */
    CHECK(beacon_net_failure_label(browser, 0) == NULL, "a request that did not fail has no failure label");
    CHECK(beacon_net_url(browser, requests) == NULL, "one past the last row is NULL");
    CHECK(!beacon_net_at(browser, requests, &row), "and beacon_net_at says so");
    CHECK(beacon_net_request_header_name(browser, 0, 9999) == NULL, "an out-of-range header is NULL");
    CHECK(beacon_net_redirect_status(browser, 0, 9999) == 0, "an out-of-range redirect hop is 0");

    /* A file:// load meets no cache, no auth, no upgrade, no retry and no preflight, and
     * reading past the end of each list must say "nothing" in that list's own terms. */
    CHECK(row.cache_answer == BEACON_CACHE_NONE, "a file:// load was not answered from cache");
    CHECK(row.retry_count == 0 && row.preflight_count == 0 && row.auth_count == 0, "and has nothing to list");
    /* No DNS or connect time either, and that is not a reused connection: it made none. */
    CHECK(row.connection == BEACON_CONNECTION_LOCAL, "a file:// load made no connection (%u)", (unsigned)row.connection);
    char *connection = beacon_net_connection_note(browser, 0);
    CHECK(connection != NULL && strstr(connection, "Not a network request") != NULL, "and the note says so (%s)",
          connection ? connection : "null");
    beacon_string_free(connection);
    CHECK(beacon_net_connection_note(browser, requests) == NULL, "one past the last row has no connection note");
    CHECK(beacon_net_tls_host(browser, 0) == NULL && beacon_net_tls_fingerprint(browser, 0) == NULL,
          "and no TLS failure");
    CHECK(beacon_net_cache_outcome(browser, 0, 9999) == BEACON_CACHE_NONE, "an out-of-range cache entry is NONE");
    CHECK(beacon_net_cache_label(browser, 0, 9999) == NULL, "and has no label");
    CHECK(beacon_net_auth_challenges(browser, 0, 9999) == NULL && !beacon_net_auth_retried(browser, 0, 9999),
          "an out-of-range auth entry is NULL and false");
    CHECK(beacon_net_upgrade_reason(browser, 0, 9999) == NULL && beacon_net_change_label(browser, 0, 9999) == NULL,
          "an out-of-range upgrade or change is NULL");
    CHECK(beacon_net_retry_attempt(browser, 0, 9999) == 0 && beacon_net_retry_delay_us(browser, 0, 9999) == BEACON_ABSENT,
          "an out-of-range retry is 0 and BEACON_ABSENT");
    CHECK(beacon_net_preflight_us(browser, 0, 9999) == BEACON_ABSENT, "an out-of-range preflight is BEACON_ABSENT");

    beacon_net_clear(browser);
    CHECK(beacon_net_snapshot(browser, 0) == 0, "clearing empties the panel");
    CHECK(beacon_net_captured_body_bytes(browser) == 0, "and the held bodies with it");

    /* ── settings ──────────────────────────────────────────────────────── */
    printf("\nsettings\n");
    size_t settings = beacon_settings_snapshot(browser, "");
    CHECK(settings > 0, "the engine has settings to show (%zu)", settings);
    char *key = beacon_setting_key(browser, 0);
    char *value = beacon_setting_value(browser, 0);
    CHECK(key != NULL && value != NULL, "a row has a key and a value (%s)", key ? key : "null");
    beacon_string_free(key);
    beacon_string_free(value);
    CHECK(beacon_setting_key(browser, settings) == NULL, "one past the last setting is NULL");

    size_t narrowed = beacon_settings_snapshot(browser, "useragent");
    CHECK(narrowed > 0 && narrowed < settings, "a filter narrows the list (%zu of %zu)", narrowed, settings);
    CHECK(beacon_settings_snapshot(browser, "nothing-matches-this-xyzzy") == 0, "a filter matching nothing gives nothing");

    /* A key whose value is a known enum: the store must take a legal value and refuse an
     * illegal one, rather than storing nonsense a later read has to cope with. */
    beacon_settings_snapshot(browser, "useragent.tab.close_button");
    CHECK(beacon_setting_choice_count(browser, 0) > 0, "a constrained setting offers its choices");
    CHECK(beacon_setting_set(browser, "useragent.tab.close_button", "left"), "a legal value is accepted");
    beacon_settings_snapshot(browser, "useragent.tab.close_button");
    char *changed = beacon_setting_value(browser, 0);
    CHECK(changed && strcmp(changed, "left") == 0, "and reads back (%s)", changed ? changed : "null");
    beacon_string_free(changed);
    CHECK(beacon_setting_is_modified(browser, 0), "the row is marked as changed from its default");
    CHECK(!beacon_setting_set(browser, "useragent.tab.close_button", "sideways"), "an illegal value is refused");
    CHECK(beacon_setting_reset(browser, "useragent.tab.close_button"), "and reset puts it back");
    beacon_settings_snapshot(browser, "useragent.tab.close_button");
    CHECK(!beacon_setting_is_modified(browser, 0), "which clears the mark");
    CHECK(!beacon_setting_set(browser, "no.such.setting.at.all", "1"), "an unknown key is refused");

    /* What the schema says beyond the type: a label, a unit, a kind, choice labels. */
    beacon_settings_snapshot(browser, "useragent.colorpicker.details");
    char *label = beacon_setting_label(browser, 0);
    CHECK(label != NULL && label[0] != '\0', "a setting has a label (%s)", label ? label : "null");
    beacon_string_free(label);
    char *choice_label = beacon_setting_choice_label(browser, 0, 1);
    CHECK(choice_label && strcmp(choice_label, "No CSS list") == 0, "a choice reads by its label (%s)",
          choice_label ? choice_label : "null");
    beacon_string_free(choice_label);
    char *choice_description = beacon_setting_choice_description(browser, 0, 1);
    CHECK(choice_description != NULL, "and says what it does");
    beacon_string_free(choice_description);

    beacon_settings_snapshot(browser, "renderer.gpu.msaa_samples");
    int64_t lo = 0, hi = 0;
    CHECK(beacon_setting_choice_count(browser, 0) == 4 && !beacon_setting_range(browser, 0, &lo, &hi),
          "a list of numbers is a choice, not a range");

    beacon_settings_snapshot(browser, "useragent.fonts.scale");
    double flo = 0, fhi = 0;
    CHECK(beacon_setting_float_range(browser, 0, &flo, &fhi) && flo == 0.25 && fhi == 10.0,
          "a float setting has float bounds (%g-%g)", flo, fhi);
    char *unit = beacon_setting_unit(browser, 0);
    CHECK(unit && strcmp(unit, "x") == 0, "and a unit (%s)", unit ? unit : "null");
    beacon_string_free(unit);

    beacon_settings_snapshot(browser, "renderer.clear_color");
    CHECK(beacon_setting_kind(browser, 0) == BEACON_SETTING_KIND_COLOR, "a color is a color");

    beacon_settings_snapshot(browser, "net.timeout.connect_secs");
    CHECK(beacon_setting_needs_restart(browser, 0), "a setting read once says so");
    beacon_settings_snapshot(browser, "net.http.max_redirects");
    CHECK(!beacon_setting_needs_restart(browser, 0), "one applied at once does not");

    beacon_settings_snapshot(browser, "net.document.max_bytes");
    CHECK(beacon_setting_kind(browser, 0) == BEACON_SETTING_KIND_SIZE, "a byte size is a size");
    CHECK(beacon_setting_set(browser, "net.document.max_bytes", "20 MiB"), "and takes a unit");
    beacon_settings_snapshot(browser, "net.document.max_bytes");
    char *size = beacon_setting_value_text(browser, 0);
    CHECK(size && strcmp(size, "20 MiB") == 0, "and shows in one (%s)", size ? size : "null");
    beacon_string_free(size);
    CHECK(!beacon_setting_set(browser, "net.document.max_bytes", "lots"), "text that is no size is refused");
    CHECK(beacon_setting_reset(browser, "net.document.max_bytes"), "and reset puts it back");

    beacon_settings_snapshot(browser, "useragent.fonts.minimum_size");
    char *name = beacon_setting_value_name(browser, 0);
    CHECK(name && strcmp(name, "off") == 0, "a special value has a name (%s)", name ? name : "null");
    beacon_string_free(name);

    /* ── DNS settings by mode ──────────────────────────────────────────── */
    printf("\ndns settings\n");
    const char *doh_url = "dns.remote.doh.url";
    /* The profile is kept between runs. */
    beacon_setting_reset(browser, "dns.mode");
    beacon_setting_reset(browser, doh_url);
    beacon_setting_reset(browser, "dns.remote.dot.server");
    beacon_setting_reset(browser, "dns.remote.bootstrap");

    CHECK(beacon_settings_snapshot(browser, doh_url) == 1, "the DoH URL is a setting");
    char *unused = beacon_setting_unused(browser, 0);
    CHECK(unused != NULL && unused[0] != '\0', "which the default mode does not use (%s)", unused ? unused : "null");
    beacon_string_free(unused);
    CHECK(beacon_setting_unused(browser, 1) == NULL, "one past the last setting gives no reason");
    CHECK(beacon_setting_provider_count(browser, 0) == 0, "a setting other than the mode offers no providers");
    beacon_settings_snapshot(browser, "dns.mode");
    CHECK(beacon_setting_unused(browser, 0) == NULL, "the mode itself is always used");
    CHECK(beacon_setting_provider_count(browser, 0) == 0, "and offers no providers while it takes none");
    CHECK(!beacon_dns_provider_use(browser, 0), "so none can be picked");

    CHECK(beacon_setting_set(browser, "dns.mode", "doh"), "the mode can be DoH");
    beacon_settings_snapshot(browser, doh_url);
    CHECK(beacon_setting_unused(browser, 0) == NULL, "which uses the DoH URL");

    char *problem = beacon_setting_problem(browser, doh_url, "http://dns.example/q");
    CHECK(problem != NULL && problem[0] != '\0', "a wrong URL says what is wrong (%s)", problem ? problem : "null");
    beacon_string_free(problem);
    CHECK(!beacon_setting_set(browser, doh_url, "http://dns.example/q"), "and is refused");
    CHECK(beacon_setting_problem(browser, doh_url, "https://dns.example/q") == NULL, "a right one has no problem");
    CHECK(beacon_setting_problem(browser, doh_url, "") == NULL, "nor has an empty one");
    CHECK(beacon_setting_problem(browser, "no.such.setting.at.all", "1") == NULL, "nor an unknown key");
    CHECK(beacon_setting_problem(browser, NULL, "1") == NULL && beacon_setting_problem(browser, doh_url, NULL) == NULL,
          "NULL has no problem either");
    CHECK(beacon_setting_problem(browser, doh_url, "\xff\xfe") == NULL && !beacon_setting_set(browser, doh_url, "\xff\xfe"),
          "text that is not UTF-8 is not judged, and refused");

    beacon_settings_snapshot(browser, "dns.mode");
    size_t providers = beacon_setting_provider_count(browser, 0);
    CHECK(providers > 1, "DoH offers providers (%zu)", providers);
    CHECK(beacon_setting_provider_count(browser, 1) == 0, "one past the last setting offers none");
    for (size_t i = 0; i < providers; i++) {
        char *provider = beacon_dns_provider_name(browser, i);
        char *about = beacon_dns_provider_about(browser, i);
        char *policy = beacon_dns_provider_privacy_policy(browser, i);
        CHECK(provider && provider[0] && about && about[0] && policy && strncmp(policy, "https://", 8) == 0,
              "a provider has a name, a note and a privacy policy (%s)", provider ? provider : "null");
        beacon_string_free(provider);
        beacon_string_free(about);
        beacon_string_free(policy);
        CHECK(!beacon_dns_provider_is_used(browser, i), "and is not picked for the user");
    }
    CHECK(!beacon_dns_server_is_custom(browser), "no server is nobody's own");
    CHECK(beacon_dns_provider_name(browser, providers) == NULL && beacon_dns_provider_about(browser, providers) == NULL &&
              beacon_dns_provider_privacy_policy(browser, providers) == NULL,
          "one past the last provider is NULL");
    CHECK(!beacon_dns_provider_is_used(browser, providers) && !beacon_dns_provider_use(browser, providers),
          "and can neither be used nor picked");

    CHECK(beacon_dns_provider_use(browser, 1), "a provider can be picked");
    CHECK(beacon_dns_provider_is_used(browser, 1) && !beacon_dns_provider_is_used(browser, 0), "and is the one in use");
    beacon_settings_snapshot(browser, doh_url);
    char *server = beacon_setting_value(browser, 0);
    CHECK(server && strncmp(server, "https://", 8) == 0, "its server is filled in (%s)", server ? server : "null");
    beacon_string_free(server);
    CHECK(beacon_setting_set(browser, doh_url, "https://dns.example/q"), "the server can be edited after");
    CHECK(beacon_dns_server_is_custom(browser) && !beacon_dns_provider_is_used(browser, 1), "which makes it the user's own");

    beacon_setting_reset(browser, "dns.mode");
    beacon_setting_reset(browser, doh_url);
    beacon_setting_reset(browser, "dns.remote.dot.server");
    beacon_setting_reset(browser, "dns.remote.bootstrap");

    char *homepage = beacon_homepage(browser);
    CHECK(homepage != NULL && homepage[0] != '\0', "there is a homepage to open a tab on (%s)", homepage ? homepage : "null");
    beacon_string_free(homepage);

    /* ── what is under the pointer ─────────────────────────────────────── */
    printf("\nhit testing\n");
    BeaconTabId link_tab = beacon_open_tab(browser, url_link);
    beacon_set_viewport(browser, link_tab, 1024, 768, 1.0f);
    CHECK(settle(browser, link_tab, 15000), "the link page loads");
    wait_for_frame(browser, link_tab, 5000);

    uint64_t token = beacon_hit_test(browser, link_tab, 100.0f, 100.0f);
    CHECK(token != 0, "asking what is at a point returns a token");
    CHECK(wait_for_hit(browser, token, 5000), "and the answer arrives as an event");
    char *link = beacon_hit_link(browser);
    CHECK(link != NULL && strstr(link, "beacon-ffi-b.html") != NULL, "which names the link under it (%s)", link ? link : "null");
    beacon_string_free(link);
    CHECK(beacon_hit_image(browser) == NULL, "and no image, because there is none there");
    CHECK(beacon_hit_test(browser, 0, 10.0f, 10.0f) == 0, "hit testing a tab that does not exist returns 0");

    /* ── the page's source ─────────────────────────────────────────────── */
    printf("\nview source\n");
    BeaconTabId source_tab = beacon_view_source(browser, link_tab, false);
    CHECK(source_tab != 0, "the source opens in its own tab");
    CHECK(source_tab != link_tab, "not over the page it is the source of");
    settle(browser, source_tab, 15000);
    char *source_url = beacon_tab_url(browser, source_tab);
    CHECK(source_url && strncmp(source_url, "view-source:", 12) == 0, "whose address says what it is showing (%s)",
          source_url ? source_url : "null");
    beacon_string_free(source_url);
    beacon_close_tab(browser, source_tab);
    beacon_close_tab(browser, link_tab);
    pump(browser);

    /* ── a navigation that fails ───────────────────────────────────────── */
    //
    /* Port 9 on the loopback interface refuses immediately: no DNS, no network, no waiting.
     * The shell is told, and -- the part worth checking -- the tab is left holding the
     * error page rather than whatever it had before, which it cannot do for itself. */
    printf("\nfailed navigation\n");
    BeaconTabId dead = beacon_open_tab(browser, "http://127.0.0.1:9/refused");
    beacon_set_viewport(browser, dead, 800, 600, 1.0f);
    CHECK(wait_for_event(browser, BEACON_NAVIGATION_FAILED, 15000), "a refused connection is reported to the shell");
    CHECK(wait_for_frame(browser, dead, 10000), "and the tab has a page to show afterwards");
    CHECK(!beacon_tab_is_loading(browser, dead), "with nothing still loading");
    beacon_close_tab(browser, dead);
    pump(browser);

    /* ── the DNS question ──────────────────────────────────────────────── */
    /* Port 9 on the loopback interface again, now as the DoH server. Only answered with a no:
     * an allow would ask the system's DNS. */
    printf("\ndns question\n");
    beacon_setting_set(browser, doh_url, "https://127.0.0.1:9/q");
    beacon_setting_set(browser, "dns.remote.fallback", "ask");
    CHECK(beacon_setting_set(browser, "dns.mode", "doh"), "DoH can point at a server that is not there");
    BeaconTabId lost = beacon_open_tab(browser, "http://one.invalid/");
    CHECK(wait_for_event(browser, BEACON_NAVIGATION_FAILED, 15000), "a name that cannot be looked up fails");
    CHECK(!wait_for_dns_question(browser, 1, 500), "with no question while the shell did not turn it on");
    CHECK(beacon_dns_question_heading(browser) == NULL && beacon_dns_question_text(browser) == NULL &&
              !beacon_dns_question_is_warning(browser),
          "and no texts");
    CHECK(!beacon_dns_question_answer(browser, 0, BEACON_DNS_DENY), "no question cannot be answered");

    beacon_enable_dns_question(browser);
    beacon_navigate(browser, lost, "http://two.invalid/");
    CHECK(wait_for_event(browser, BEACON_DNS_QUESTION_CHANGED, 15000), "turned on, the question is an event");
    uint64_t asked = beacon_dns_question(browser);
    CHECK(asked != 0, "and has an id");
    char *heading = beacon_dns_question_heading(browser);
    char *text = beacon_dns_question_text(browser);
    CHECK(heading && strstr(heading, "two.invalid") != NULL, "its heading names the site (%s)", heading ? heading : "null");
    CHECK(text && strstr(text, "127.0.0.1") != NULL, "its text names the server (%s)", text ? text : "null");
    beacon_string_free(heading);
    beacon_string_free(text);
    CHECK(!beacon_dns_question_is_warning(browser), "a server that is not there is no warning");
    for (int choice = BEACON_DNS_DENY; choice <= BEACON_DNS_CLOSE; choice++) {
        char *says = beacon_dns_choice_label(browser, (BeaconDnsChoice)choice);
        CHECK(says != NULL && says[0] != '\0', "a choice has a label (%s)", says ? says : "null");
        beacon_string_free(says);
    }
    CHECK(beacon_dns_choice_label(browser, (BeaconDnsChoice)4) == NULL, "one past the last choice has none");
    CHECK(!beacon_dns_question_answer(browser, asked, (BeaconDnsChoice)4), "and answers nothing");
    CHECK(!beacon_dns_question_answer(browser, asked + 1, BEACON_DNS_DENY), "nor does the id of another question");
    beacon_close_tab(browser, lost);
    pump(browser);
    CHECK(beacon_dns_question(browser) == asked, "the question outlives the tab that led to it");

    CHECK(beacon_setting_set(browser, "dns.mode", "system"), "the DNS settings can change under it");
    CHECK(wait_for_event(browser, BEACON_DNS_QUESTION_CHANGED, 5000) && beacon_dns_question(browser) == 0,
          "which takes the question back");
    CHECK(!beacon_dns_question_answer(browser, asked, BEACON_DNS_DENY), "so it cannot be answered any more");

    beacon_setting_set(browser, "dns.mode", "doh");
    lost = beacon_open_tab(browser, "http://three.invalid/");
    CHECK(wait_for_dns_question(browser, 1, 15000), "a new lookup asks again");
    uint64_t next = beacon_dns_question(browser);
    CHECK(next != asked && !beacon_dns_question_answer(browser, asked, BEACON_DNS_DENY) && beacon_dns_question(browser) == next,
          "and the old id does not answer it");
    CHECK(beacon_dns_question_answer(browser, next, BEACON_DNS_DENY), "its own does");
    CHECK(beacon_dns_question(browser) == 0, "which takes it away at once");
    CHECK(!beacon_dns_question_answer(browser, next, BEACON_DNS_DENY), "and it is answered once");
    CHECK(wait_for_event(browser, BEACON_DNS_QUESTION_CHANGED, 5000), "the shell's other windows hear of it");
    beacon_close_tab(browser, lost);
    beacon_setting_reset(browser, "dns.mode");
    beacon_setting_reset(browser, "dns.remote.fallback");
    beacon_setting_reset(browser, doh_url);
    pump(browser);

    /* ── crashes and forward history ───────────────────────────────────── */
    CHECK(beacon_tab_crash_reason(browser, tab) == NULL, "a healthy tab has no crash reason");
    CHECK(!beacon_revive_tab(browser, 999999), "reviving a tab that does not exist fails rather than crashing");
    CHECK(!beacon_revive_tab(browser, tab), "and so does reviving one that did not crash");

    /* `tab` was walked back and forward earlier, so it has somewhere forward to go or it
     * does not -- either way count and rows must agree. */
    size_t forward = beacon_forward_snapshot(browser, tab);
    CHECK(beacon_forward_url(browser, forward) == NULL, "one past the last forward entry is NULL");
    if (forward > 0) {
        char *ahead = beacon_forward_url(browser, 0);
        CHECK(ahead != NULL, "a reported forward entry has a URL");
        beacon_string_free(ahead);
    } else {
        CHECK(beacon_forward_url(browser, 0) == NULL, "nothing ahead means no readable rows");
    }

    /* ── the session ───────────────────────────────────────────────────── */
    /* Written as the browser ran, without anyone asking it to. */
    size_t session = beacon_session_snapshot(browser);
    CHECK(session > 0, "the open tabs were saved for the next start (%zu)", session);
    char *saved = beacon_session_url(browser, 0);
    CHECK(saved != NULL && saved[0] != '\0', "a saved tab has a URL (%s)", saved ? saved : "null");
    beacon_string_free(saved);
    CHECK(beacon_session_url(browser, session) == NULL, "one past the last saved tab is NULL");

    /* Progress and favicon: a settled local page has neither, and must say so cleanly. */
    CHECK(beacon_tab_progress(browser, tab) == -1.0, "a settled tab reports no progress");
    size_t icon_len = 12345;
    const uint8_t *icon = beacon_tab_favicon(browser, tab, &icon_len);
    CHECK(icon == NULL && icon_len == 0, "a page with no favicon returns NULL and zeroes the length");

    beacon_free(browser);

    printf("\n%s (%d failure%s)\n", failures ? "FAILED" : "all checks passed", failures, failures == 1 ? "" : "s");
    return failures ? 1 : 0;
}
