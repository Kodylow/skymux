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
 *   "saved_pages_dir": "/path/to/a/private/folder"
 * }
 *
 * saved_pages_dir is optional. With it, http://<http_listen>/page?url=... opens a page saved there
 * at once, with or without a relay or a connection.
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
 * [{"url": "https://...", "title": "...", "saved_at": <seconds since 1970>, "bytes": <size>}]
 */
char *skymux_saved_pages_json(const char *dir);

/**
 * Returns 1 when the page at `url` is saved in the folder `dir`, so that it opens without a relay,
 * 0 when it is not, or a negative number for a bad argument. Works whether or not the engine runs.
 */
int32_t skymux_is_page_saved(const char *dir, const char *url);

/**
 * Remove the saved page whose "url" is `url` from the folder `dir`. Works whether or not the
 * engine runs. Returns 0, also when the page was not there, or non-zero on error.
 */
int32_t skymux_remove_saved_page(const char *dir, const char *url);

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
 * Stop the embedded SkyMux daemon and release all carrier connections.
 */
void skymux_stop(void);

/**
 * Free a string returned by skymux_status_json(), skymux_diagnostics_json(),
 * skymux_run_ab_probe(), skymux_saved_pages_json(), skymux_record_wifi(), or
 * skymux_last_error().
 */
void skymux_free_string(char *ptr);

#ifdef __cplusplus
}
#endif

#endif /* SKYMUX_FFI_H */
