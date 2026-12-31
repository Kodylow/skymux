#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <time.h>
#include <unistd.h>
#include "skymux.h"

int main(int argc, char **argv) {
    if (argc < 2) {
        fprintf(stderr, "Usage: %s '<config_json>'\n", argv[0]);
        return 2;
    }
    int32_t rc = skymux_start(argv[1]);
    if (rc != 0) {
        char *err = skymux_last_error();
        fprintf(stderr, "skymux_start failed (%d): %s\n", rc, err ? err : "unknown");
        if (err) skymux_free_string(err);
        return 1;
    }
    // The engine starts connecting asynchronously. Wait for the pool, even on busy CI hosts.
    struct timespec deadline, now;
    clock_gettime(CLOCK_MONOTONIC, &deadline);
    deadline.tv_sec += 8;
    for (;;) {
        char *status = skymux_status_json();
        if (!status) {
            fprintf(stderr, "skymux_status_json returned NULL\n");
            skymux_stop();
            return 1;
        }
        if (strstr(status, "\"live_carriers\":4")) {
            printf("%s\n", status);
            skymux_free_string(status);
            break;
        }
        clock_gettime(CLOCK_MONOTONIC, &now);
        if (now.tv_sec > deadline.tv_sec ||
            (now.tv_sec == deadline.tv_sec && now.tv_nsec >= deadline.tv_nsec)) {
            fprintf(stderr, "FAIL: expected live_carriers == 4, last status: %s\n", status);
            skymux_free_string(status);
            skymux_stop();
            return 1;
        }
        skymux_free_string(status);
        usleep(20000);
    }
    skymux_stop();
    printf("C_FFI_INTEGRATION_TEST: PASS\n");
    return 0;
}
