#ifndef SKYMUX_FFI_H
#define SKYMUX_FFI_H

#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

/**
 * Start the SkyMux embedded client daemon inside a mobile or desktop app.
 *
 * All local listen addresses MUST bind to loopback (127.0.0.0/8 or ::1).
 * `control_listen` is optional and should be omitted on mobile builds.
 *
 * config_json: UTF-8 JSON object:
 * {
 *   "relay": "relay.example.com:443",
 *   "server_name": "relay.example.com",
 *   "ca_cert_path": "/path/to/ca.crt",
 *   "cert_path": "/path/to/client.crt",
 *   "key_path": "/path/to/client.key",
 *   "auth_token": "optional-wss-bearer-token",
 *   "relay_spki_pin_sha256": "optional-sha256/<base64>",
 *   "carriers": 8,
 *   "socks_listen": "127.0.0.1:1080",
 *   "http_listen": "127.0.0.1:8080",
 *   "accel_listen": "127.0.0.1:8081",
 *   "direct_sites": ["example.com"],   optional, see skymux_set_direct_sites()
 *   "always_relay": false,
 *   "saved_pages_dir": "/path/to/a/private/folder",
 *   "lesson_file": "/path/to/a/private/file",
 *   "share_learning": false
 * }
 *
 * always_relay is optional. By default, sites that are closer than the relay are opened directly.
 * They see this device's own address, and the network can see which sites are opened. true sends them
 * through the relay too. While no relay answers, sites are opened directly either way.
 *
 * saved_pages_dir is optional. With it, http://<http_listen>/page?url=... opens a page saved there
 * at once, with or without a relay or a connection.
 *
 * lesson_file is optional. The settings that the relay found to work best are kept there for the
 * next start. share_learning is true only if the person agreed to try settings and tell the relay
 * how they did (docs/learning.md says what is shared).
 *
 * Returns 0 on success, non-zero on error.
 */
int32_t skymux_start(const char *config_json);

/**
 * Carry the packets of a VPN interface through the running engine, so that every app is
 * covered and not only those that obey the VPN's proxy setting. Call it after skymux_start().
 *
 * fd: the interface's file descriptor. This function takes ownership in every case: the engine
 * closes it on failure, on skymux_stop() and when skymux_start() replaces the engine. On Android
 * pass the result of ParcelFileDescriptor.detachFd().
 *
 * options_json: UTF-8 JSON object with both of these keys:
 * {
 *   "mtu": 1500,
 *   "dns_servers": ["192.0.2.53"]   the network's own, for unusual record types only
 * }
 *
 * The VPN must send DNS queries to 198.18.0.1 and route 198.18.0.0/15 to the interface.
 * The engine's own connections must stay outside the VPN.
 *
 * Returns 0 on success, non-zero on error.
 */
int32_t skymux_attach_tun(int32_t fd, const char *options_json);

/**
 * Returns a newly allocated UTF-8 JSON string containing live PoolMetrics,
 * or NULL if the daemon is not running. Free with skymux_free_string().
 */
char *skymux_status_json(void);

/**
 * Returns a newly allocated UTF-8 JSON string containing the redacted
 * Flight Recorder DiagnosticBundle (metrics + A/B probe history + events),
 * or NULL if the daemon is not running. Free with skymux_free_string().
 */
char *skymux_diagnostics_json(void);

/**
 * Run an interleaved Direct vs SkyMux SOCKS5 vs optional 1-RTT Edge A/B probe
 * directly in-process without opening a local control HTTP server.
 *
 * target_url: optional UTF-8 URL (pass NULL or "" for default probe target).
 * rounds: number of interleaved rounds (pass 0 to default to 3).
 *
 * Returns a newly allocated UTF-8 JSON string containing AbProbeRun, or NULL
 * on failure (call skymux_last_error() for details). Free with skymux_free_string().
 */
char *skymux_run_ab_probe(const char *target_url, uint32_t rounds);

/**
 * Returns the last error message (UTF-8), or NULL if none. Free with skymux_free_string().
 */
char *skymux_last_error(void);

/** Results of skymux_save_page(). An earlier copy of the page is kept in every case. */
#define SKYMUX_SAVE_OK 0
/** The engine is stopped, runs without a relay, or was started without saved_pages_dir. */
#define SKYMUX_SAVE_NO_RELAY 1
/** `url` is not a web address. */
#define SKYMUX_SAVE_NOT_AN_ADDRESS 2
/** `url` may hold a secret, such as a sign-in code, so it was not sent to the relay. */
#define SKYMUX_SAVE_PRIVATE_ADDRESS 3
/** The relay does not allow Express pages. */
#define SKYMUX_SAVE_TURNED_OFF 4
/** The page shows nothing useful without its scripts, or is not a web page. */
#define SKYMUX_SAVE_NO_SIMPLE_VERSION 5
/** The page or the relay could not be reached, or the page did not arrive whole. */
#define SKYMUX_SAVE_NOT_LOADED 6
/** 100 pages are saved already. */
#define SKYMUX_SAVE_FULL 7
/** The device could not store the page. */
#define SKYMUX_SAVE_STORAGE 8

/**
 * Save the page at `url` on this device, or bring its saved copy up to date by loading what
 * changed. The relay loads the page without cookies, and can read it.
 *
 * Blocks until the page is stored, usually for seconds and at worst for about a minute, so call it
 * on a background thread. Other calls work meanwhile. If the process ends first, nothing is stored
 * and an earlier copy stays as it was.
 *
 * user_agent, accept_language: what the device's browser sends, so that the page suits it. Either
 * may be "".
 *
 * Returns a SKYMUX_SAVE_* value, or a negative number for a bad argument or an internal error.
 * Unless it is SKYMUX_SAVE_OK, skymux_last_error() has a sentence that says why.
 */
int32_t skymux_save_page(const char *url, const char *user_agent, const char *accept_language);

/**
 * Returns the pages saved in the folder `dir`, newest first, as a newly allocated JSON array, or
 * NULL on error. Works whether or not the engine runs. Free with skymux_free_string().
 *
 * [{"url": "https://...", "title": "...", "kind": "picked", "saved_at": <seconds since 1970>,
 *   "is_unchecked": false, "bytes": <size>}]
 *
 * "kind" says why the page is here: "picked" (someone saved it, and it is kept current), "later"
 * (someone asked for it once, when it could not load), "kept" (it did not open for lack of a
 * connection and loaded afterwards; it goes after a week), or one that SkyMux packed by itself:
 * "visited" (a site opened often) or "linked" (a story on a page that is kept current).
 *
 * "is_unchecked" is true for a copy that came from another device until the relay has loaded the
 * same page. Say so next to it: whoever sent it could have changed anything in it.
 */
char *skymux_saved_pages_json(const char *dir);

/**
 * Returns the page whose "url" is `url` from the folder `dir` as
 * {"html": "...", "saved_at": <seconds since 1970>, "is_unchecked": false}, a newly allocated
 * string, or NULL when it is not saved. Works whether or not the engine runs. Free with
 * skymux_free_string().
 *
 * The page comes from a website. Show it with scripts and network access off. Its links lead to
 * /page?url=<address>, and its search forms to /find?url=<address>&<fields>.
 *
 * "is_unchecked" is as in skymux_saved_pages_json(). Ask before showing such a copy, and let none
 * of its forms send anything: whoever sent it could have written a false sign-in page.
 */
char *skymux_saved_page_json(const char *dir, const char *url);

/**
 * Returns 1 when the page at `url` is saved in the folder `dir`, so that it opens without a relay,
 * 0 when it is not, or a negative number for a bad argument. Works whether or not the engine runs.
 */
int32_t skymux_is_page_saved(const char *dir, const char *url);

/**
 * Remove the saved page whose "url" is `url` from the folder `dir`. Works whether or not the
 * engine runs. Returns 0, also when the page was not there, or non-zero on error. A page that
 * SkyMux packed by itself is not packed again.
 */
int32_t skymux_remove_saved_page(const char *dir, const char *url);

/**
 * Write saved pages from the folder `dir` to the file `path`, for another device. `url` is the
 * "url" of one page, or NULL for all that someone asked for, without those that SkyMux packed by
 * itself. Name the file *.skymuxpages. Works whether or not the engine runs. Returns 0, or non-zero
 * on error, also when there is no such page.
 */
int32_t skymux_send_pages(const char *dir, const char *url, const char *path);

/**
 * Keep the pages in the file `path`, which another device sent, in the folder `dir`. A page that is
 * there already stays as it is. Opening one asks the relay for the same page first. Removes the
 * file before reading it, also when it holds no pages. Works whether
 * or not the engine runs. Returns {"added": <pages>, "had": <pages>, "left_out": <pages>} as a
 * newly allocated JSON object, or NULL when the file holds no pages or they could not be stored.
 * Free with skymux_free_string().
 */
char *skymux_receive_pages(const char *dir, const char *path);

/**
 * Returns what SkyMux packs in the folder `dir` by itself, as a newly allocated JSON object, or
 * NULL on error. Works whether or not the engine runs. Free with skymux_free_string().
 *
 * {"is_on": false,        keep picked pages current, and pack what the next three allow
 *  "links": false,        stories that those pages link to
 *  "sites": false,        front pages of sites opened often, counted on this device only
 *  "mobile_data": false,  also on a network where data costs money
 *  "kept_on_mobile_data": false,  load kept pages there too, whatever "is_on" says
 *  "later": [{"url": "https://...", "problem": <null, or why SkyMux stopped trying>,
 *             "is_kept": <whether it came from "keep">, ...}],
 *  "arrived": [{"url": "https://...", "title": "..."}],  kept pages that loaded and nobody has seen
 *  "packed_at": <seconds since 1970, or 0>, "problem": <null, or why the last packing stopped>,
 *  "bytes": <space of all saved pages>, "packed": <how many SkyMux packed by itself>}
 */
char *skymux_pack_json(const char *dir);

/**
 * Change what SkyMux packs in the folder `dir`. Works whether or not the engine runs, and a running
 * engine loads what was asked for as soon as it has a connection. `change_json` is one of:
 *
 * {"choices": {"is_on": true, "links": true, "sites": false, "mobile_data": false}}
 * {"later": "https://..."}         load this page once there is a connection
 * {"keep": "https://..."}          this page did not open for lack of a connection, so load it once
 *                                  there is one. Never over a network where data costs money unless
 *                                  "kept_on_mobile_data" is on, nor before the app has said what data
 *                                  costs. An address that may do more than show a page is an error
 * {"forget_later": "https://..."}  no longer load it
 * {"seen": "https://..."}          someone opened this kept page
 * "all_seen"                       someone saw which kept pages are here
 * {"visited": "https://..."}       someone opened this in the app's own browser; keeps the site only,
 *                                  and nothing unless "sites" is on
 * "pack_soon"                      a page was picked, so do not wait for the next round
 * "remove_packed"                  remove every page that SkyMux packed by itself
 *
 * Returns 0, or non-zero on error, such as an address that may hold a secret.
 */
int32_t skymux_pack_change(const char *dir, const char *change_json);

/**
 * Load the pages that people asked for, and do the packing that they turned on if it is due. Uses
 * its own connections, so it works while the engine is stopped and does not disturb a running one.
 * The relay loads the pages, and can read them.
 *
 * config_json: as for skymux_start(), with saved_pages_dir. No listener is opened.
 * is_metered: non-zero when data costs money here. Nothing is loaded then, unless that is allowed.
 *
 * Blocks until everything is stored, which can take minutes, so call it on a background thread.
 * Returns {"loaded": <pages>, "failed": <pages>, "problem": <null, or why it stopped early>} as a
 * newly allocated string, or NULL on error. Free with skymux_free_string().
 */
char *skymux_pack(const char *config_json, const char *user_agent, const char *accept_language,
                  int32_t is_metered);

/** End the skymux_pack() in progress. Pages that have arrived stay. */
void skymux_pack_stop(void);

/** The device has no usable network. Reconnect attempts pause until another event arrives. */
#define SKYMUX_NETWORK_LOST 0
/**
 * The device moved to a different network. Relay Mode replaces its connections now, and
 * Direct Mode forgets the addresses it looked up on the old network.
 */
#define SKYMUX_NETWORK_CHANGED 1
/** The device woke, or its network became usable. Connections are checked now. */
#define SKYMUX_DEVICE_WOKE 2

/**
 * Tell the running engine about a network or power change, so that it recovers at once
 * instead of waiting for timeouts. Returns without blocking, and does nothing when the
 * engine is stopped or `event` is not one of the values above.
 */
void skymux_network_event(int32_t event);

/**
 * Use a second network of this device beside the main one, such as mobile data beside Wi-Fi. The
 * relay puts the two together, so this needs Relay Mode. It connects only while the device moves
 * enough data to need it, and stops by itself at the allowance.
 *
 * Mobile data costs money: call this only when the person asked for it, and never while the device
 * is in flight mode or on a plane.
 *
 * options_json: UTF-8 JSON object, or NULL to stop:
 * {
 *   "android_network": 432902426637,   Network.getNetworkHandle(), on Android
 *   "interface": "en7",                or the name of an interface, on other systems
 *   "allowance_bytes": 500000000       most it may carry from now on, in both directions
 * }
 *
 * skymux_status_json() has "extra_network": {"on", "carriers", "used_bytes"}, where used_bytes
 * counts from skymux_start(). Calling this again starts a new allowance. skymux_start() turns the
 * second network off.
 *
 * Returns 0 on success, non-zero on error.
 */
int32_t skymux_use_extra_network(const char *options_json);

/**
 * Replace the sites that the running engine opens without the relay, such as ones that turn away
 * visitors from data centres. Each entry also covers its subdomains. These sites see this device's
 * own address, and so does the Wi-Fi's owner see their names, as without SkyMux. Call this only for
 * sites that the person chose, and tell them so.
 *
 * sites_json: UTF-8 JSON array of names or addresses, such as ["example.com"]. [] empties the list.
 * skymux_start() takes the same array as "direct_sites".
 *
 * Open connections of sites that changed sides end, so that apps connect again the new way.
 * Returns 0 on success. On an error, including when the engine is stopped, the old list stays.
 */
int32_t skymux_set_direct_sites(const char *sites_json);

/**
 * Tell the running engine whether data costs money on the current network (non-zero when it does).
 * After this, the engine packs what was turned on with skymux_pack_change() by itself, over the
 * connections it already has. Say it after every start and whenever the network changes. An app
 * that calls skymux_pack() from its own background jobs should not call this. Does nothing when the
 * engine is stopped.
 */
void skymux_set_metered(int32_t is_metered);

/**
 * Start or stop loading the text of up to 12 pages that an open Express page links to, so that a tap
 * shows it at once (non-zero to start). The relay can read those pages, so call it only with what the
 * person chose, and stop it where data costs money. It is off after every start. Stopping also
 * forgets the pages that are here. Does nothing when the engine is stopped.
 */
void skymux_load_next_pages(int32_t on);

/**
 * Tell the engine which DNS servers the network has now, as a JSON array of addresses. Call it when
 * the device moves to another network, because those given to skymux_attach_tun() often answer only on
 * the one before. They are asked for unusual record types only. Does nothing without a VPN interface.
 *
 * Returns 0 on success, non-zero when the list can't be read.
 */
int32_t skymux_use_dns_servers(const char *servers_json);

/**
 * Start or stop looking websites up at Cloudflare while there is no relay (non-zero to start), for
 * networks that are slow at it. Cloudflare then learns which sites are opened, and filters in the
 * network's own name server are skipped, so call it only with what the person chose. It is off after
 * every start. Turn it off while the device uses another provider for this, such as Android's
 * Private DNS, or while that isn't known. Does nothing when the engine is stopped.
 */
void skymux_use_fast_names(int32_t on);

/**
 * Start or stop trying settings and telling the relay how they did, in the running engine
 * (non-zero to start). Call it only with what the person chose, and pass the same choice to
 * skymux_start() as "share_learning". Does nothing when the engine is stopped.
 */
void skymux_share_learning(int32_t share);

/**
 * Measure the Wi-Fi this device is on (delay, lost packets, speed, open ports, UDP) and save
 * the record in the folder `dir`. Blocks for about a minute, so call it on a background thread.
 * Works while the engine is stopped, and uses up to 35 MB of data.
 *
 * context_json: optional UTF-8 JSON kept with the record, such as the airline. May be NULL.
 *
 * Returns a newly allocated UTF-8 JSON string, either {"record": {...}} or {"error": "<code>"},
 * where the code is one of sign_in, offline, stopped, busy, storage or failed. Returns NULL only
 * for invalid arguments. Free with skymux_free_string().
 */
char *skymux_record_wifi(const char *dir, const char *context_json);

/** Which step of 1 to 6 a recording is at, or 0 when there is none. */
int32_t skymux_record_step(void);

/** Stop the recording in progress. Nothing is saved. */
void skymux_record_stop(void);

/**
 * Find out why the internet is slow here, name the part to blame and try the fix that fits. Blocks
 * for up to a minute, so call it on a background thread. Works while the engine is stopped, and uses
 * up to 60 MB of data.
 *
 * options_json: UTF-8 JSON object. Every key is optional:
 * {
 *   "router": "192.168.1.1",          the network's router, IPv4 only
 *   "name_servers": ["192.168.1.1"],  the network's own
 *   "wifi": {"signal_dbm": -62, "frequency_mhz": 5180},
 *                                     what the radio says, to tell a weak signal from crowded Wi-Fi
 *   "website": "example.com",         one website to check too
 *   "config": {...}                   the config for skymux_start with the saved relay, to try Boost
 * }
 * If share_learning is true in that config, the result also waits beside lesson_file for the relay:
 * the name of the worst cause, the fix that was tried and both times, never the website. The file is
 * called "checkups". Delete it when the person stops sharing, because the engine may be stopped then.
 *
 * Returns a newly allocated UTF-8 JSON string, or NULL for invalid arguments:
 * {
 *   "findings": [{"cause": "wifi", "page_seconds": 2.5, "title": "...", "explanation": "...",
 *                 "you": "..."}],     worst first; "you" is what only the person can do
 *   "is_complete": true,              false when the network blocks part of the check
 *   "download_mbps": 80.1, "upload_mbps": 9.5, "wifi_ms": 3.1, "internet_ms": 20.4,
 *   "busy_ms": 310.0,                 each may be null
 *   "tried": "turn_on_boost",         or "fast_names", "turn_on" or null
 *   "boost_may_help": false,          Boost fits, but couldn't be tried
 *   "page_without": 4.2,              seconds, null when no page was opened
 *   "page_with": 1.1,                 null when nothing was tried
 *   "is_better": true
 * }
 * or {"error": "<code>"} with stopped, busy or failed. Free with skymux_free_string().
 */
char *skymux_fix(const char *options_json);

/** Which step of 1 to 5 skymux_fix() is at (reach, wait, download, upload, try), or 0. */
int32_t skymux_fix_step(void);

/** Stop skymux_fix(). */
void skymux_fix_stop(void);

/**
 * Tell skymux_fix() how many bytes this device has received and sent in all, as the system counts
 * them. Call it several times a second while that runs. Without it, a busy app isn't noticed on
 * phones.
 */
void skymux_fix_traffic(uint64_t received, uint64_t sent);

/**
 * Stop the embedded SkyMux daemon and release all carrier connections.
 */
void skymux_stop(void);

/**
 * Free a string returned by skymux_status_json(), skymux_diagnostics_json(),
 * skymux_run_ab_probe(), skymux_saved_pages_json(), skymux_saved_page_json(),
 * skymux_receive_pages(), skymux_pack_json(), skymux_pack(), skymux_record_wifi(), skymux_fix(),
 * or skymux_last_error().
 */
void skymux_free_string(char *ptr);

#ifdef __cplusplus
}
#endif

#endif /* SKYMUX_FFI_H */
