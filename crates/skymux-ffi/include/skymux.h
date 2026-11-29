#ifndef SKYMUX_FFI_H
#define SKYMUX_FFI_H

#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

/**
 * Start the SkyMux embedded client daemon inside a mobile or desktop app.
 *
 * config_json: UTF-8 JSON object:
 * {
 *   "relay": "relay.example.com:443",
 *   "server_name": "relay.example.com",
 *   "ca_cert_path": "/path/to/ca.crt",
 *   "cert_path": "/path/to/client.crt",
 *   "key_path": "/path/to/client.key",
 *   "carriers": 8,
 *   "socks_listen": "127.0.0.1:1080",
 *   "http_listen": "127.0.0.1:8080",
 *   "accel_listen": "127.0.0.1:8081",
 *   "control_listen": "127.0.0.1:19840"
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
 * Returns the last error message (UTF-8), or NULL if none. Free with skymux_free_string().
 */
char *skymux_last_error(void);

/**
 * Stop the embedded SkyMux daemon and release all carrier connections.
 */
void skymux_stop(void);

/**
 * Free a string returned by skymux_status_json() or skymux_last_error().
 */
void skymux_free_string(char *ptr);

#ifdef __cplusplus
}
#endif

#endif /* SKYMUX_FFI_H */
