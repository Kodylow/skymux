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
 *   "accel_listen": "127.0.0.1:8081"
 * }
 *
 * Returns 0 on success, non-zero on error.
 */
int32_t skymux_start(const char *config_json);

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
 * skymux_run_ab_probe(), skymux_record_wifi(), or skymux_last_error().
 */
void skymux_free_string(char *ptr);

#ifdef __cplusplus
}
#endif

#endif /* SKYMUX_FFI_H */
