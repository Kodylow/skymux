// The name servers that this iPhone uses now. Swift can't call the system's resolver directly,
// because its functions are macros.

#ifndef SKYMUX_NAME_SERVERS_H
#define SKYMUX_NAME_SERVERS_H

#include <netdb.h>
#include <resolv.h>

/// Write the address of name server `index` to `text`. Returns 0 when there is no such server.
static inline int skymux_name_server(int index, char *text, socklen_t size) {
    struct __res_state state = {0};
    if (index < 0 || res_ninit(&state) != 0) return 0;
    union res_sockaddr_union servers[MAXNS];
    int count = res_getservers(&state, servers, MAXNS);
    res_ndestroy(&state);
    if (index >= count) return 0;
    const struct sockaddr *server = (const struct sockaddr *)&servers[index];
    return getnameinfo(server, server->sa_len, text, size, NULL, 0, NI_NUMERICHOST) == 0;
}

#endif
