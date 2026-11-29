#include <stdio.h>
#include <stdlib.h>
#include <string.h>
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
    usleep(450000);
    char *status = skymux_status_json();
    if (!status) {
        fprintf(stderr, "skymux_status_json returned NULL\n");
        skymux_stop();
        return 1;
    }
    printf("%s\n", status);
    int ok = (strstr(status, "\"live_carriers\":4") != NULL);
    skymux_free_string(status);
    skymux_stop();
    if (!ok) {
        fprintf(stderr, "FAIL: expected live_carriers == 4\n");
        return 1;
    }
    printf("C_FFI_INTEGRATION_TEST: PASS\n");
    return 0;
}
