#ifndef PLAYRIGHT_WEBKIT_BRIDGING_H
#define PLAYRIGHT_WEBKIT_BRIDGING_H

#include <fcntl.h>
#include <sys/mman.h>
#include <sys/stat.h>

static inline int pr_shm_open(const char *name, int oflag, unsigned short mode) {
    return shm_open(name, oflag, (mode_t)mode);
}

static inline int pr_shm_unlink(const char *name) {
    return shm_unlink(name);
}

#endif
