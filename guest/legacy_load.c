// SPDX-License-Identifier: LGPL-3.0-or-later
// Userspace SGXS loading through Intel's unmodified legacy driver (guest only).
// Supports one-shot stdin/stdout RPC and persistent virtio-serial daemon mode
// with hardware-validated Launch Token caching.
#define _GNU_SOURCE
#include "sgx_user.h"
#include <errno.h>
#include <fcntl.h>
#include <poll.h>
#include <signal.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/ioctl.h>
#include <sys/mman.h>
#include <sys/resource.h>
#include <time.h>
#include <unistd.h>

#define TOKEN_CACHE_PATH "/run/gxfp51b7-wbdi.token"
#define RPC_MAGIC 0x43505247U
#define CMD_PING 0x474E4950U
#define CMD_PONG 0x474E4F50U
#define CMD_CAPR 0x52504143U
#define CMD_STOK 0x4B4F5453U
#define CMD_GTOK 0x4B4F5447U

#define STATUS_ISGX (1U << 0)
#define STATUS_WBDI (1U << 1)
#define STATUS_TOKEN (1U << 2)
#define STATUS_TOKEN_RPC (1U << 3)
#define STATUS_STANDBY (1U << 4)

static int rpc_in_fd = STDIN_FILENO;
static int rpc_out_fd = STDOUT_FILENO;
static int daemon_mode = 0;

static uint64_t u64(const void *p) {
  uint64_t v;
  memcpy(&v, p, 8);
  return v;
}
static uint32_t u32(const void *p) {
  uint32_t v;
  memcpy(&v, p, 4);
  return v;
}
static void set64(void *p, uint64_t v) { memcpy(p, &v, 8); }
static void set32(void *p, uint32_t v) { memcpy(p, &v, 4); }
static void *aligned(size_t n) {
  void *p = NULL;
  if (posix_memalign(&p, 4096, n))
    abort();
  memset(p, 0, n);
  return p;
}

static int read_exact(int fd, void *buf, size_t n) {
  uint8_t *p = buf;
  size_t got = 0;
  while (got < n) {
    ssize_t k = read(fd, p + got, n - got);
    if (k < 0) {
      if (errno == EINTR)
        continue;
      return -1;
    }
    if (k == 0)
      return -1;
    got += (size_t)k;
  }
  return 0;
}

static int write_exact(int fd, const void *buf, size_t n) {
  const uint8_t *p = buf;
  size_t sent = 0;
  while (sent < n) {
    ssize_t k = write(fd, p + sent, n - sent);
    if (k < 0) {
      if (errno == EINTR)
        continue;
      return -1;
    }
    if (k == 0)
      return -1;
    sent += (size_t)k;
  }
  return 0;
}

static int read_file(const char *path, void *buf, size_t min, size_t max,
                     size_t *out) {
  FILE *f = fopen(path, "rb");
  if (!f)
    return -1;
  fseek(f, 0, SEEK_END);
  long len = ftell(f);
  rewind(f);
  int ok = len >= (long)min && len <= (long)max &&
           fread(buf, 1, (size_t)len, f) == (size_t)len;
  fclose(f);
  if (ok && out)
    *out = (size_t)len;
  return ok ? 0 : -1;
}

static void save_token_file(const uint8_t token[304]) {
  int fd = open(TOKEN_CACHE_PATH ".tmp", O_WRONLY | O_CREAT | O_TRUNC, 0600);
  if (fd < 0)
    return;
  if (write_exact(fd, token, 304) == 0) {
    close(fd);
    rename(TOKEN_CACHE_PATH ".tmp", TOKEN_CACHE_PATH);
  } else {
    close(fd);
    unlink(TOKEN_CACHE_PATH ".tmp");
  }
}

struct enclave {
  int fd;
  void *base;
  uint64_t size, tcs;
  uint8_t *sig;
};

static int fail(const char *what, int result) {
  fprintf(stderr, "%s failed: result=%d errno=%d (%s)\n", what, result, errno,
          strerror(errno));
  return -1;
}

static void unload(struct enclave *e) {
  if (e->base && e->base != MAP_FAILED)
    munmap(e->base, e->size);
  if (e->fd > 0)
    close(e->fd);
  free(e->sig);
  memset(e, 0, sizeof(*e));
}

static int load(const char *image, const char *signature,
                const uint8_t token[304], struct enclave *e) {
  uint8_t rec[64], *src = aligned(4096), *si = aligned(4096),
                   *secs = aligned(4096);
  int rc = -1;
  FILE *f = fopen(image, "rb");
  e->sig = aligned(4096);
  if (!f || read_file(signature, e->sig, 1808, 1808, NULL)) {
    fail("open/read sig", -1);
    goto out;
  }
  if (fread(rec, 1, 64, f) != 64 || memcmp(rec, "ECREATE", 8))
    goto out;
  e->size = u64(rec + 12);
  if (e->size < 8192 || e->size > 0x8000000 || (e->size & (e->size - 1)))
    goto out;
  if ((e->fd = open("/dev/isgx", O_RDWR)) < 0) {
    fail("open isgx", -1);
    goto out;
  }
  e->base = mmap(NULL, e->size, PROT_READ | PROT_WRITE | PROT_EXEC, MAP_SHARED,
                 e->fd, 0);
  if (e->base == MAP_FAILED) {
    fail("mmap", -1);
    goto out;
  }
  set64(secs, e->size);
  set64(secs + 8, (uint64_t)e->base);
  set32(secs + 16, u32(rec + 8));
  set32(secs + 20, u32(e->sig + 900));
  memcpy(secs + 48, e->sig + 928, 16);
  struct sgx_enclave_create create = {(uint64_t)secs};
  int ret = ioctl(e->fd, SGX_IOC_ENCLAVE_CREATE, &create);
  if (ret) {
    fail("ECREATE", ret);
    goto out;
  }
  while (fread(rec, 1, 64, f) == 64) {
    if (memcmp(rec, "EADD\0\0\0", 8)) {
      fail("bad SGXS record", -1);
      goto out;
    }
    uint64_t off = u64(rec + 8), flags = u64(rec + 16);
    unsigned short chunks = 0;
    if (off >= e->size || (off & 4095))
      goto out;
    memset(src, 0, 4096);
    memset(si, 0, 64);
    set64(si, flags);
    for (;;) {
      long pos = ftell(f);
      if (fread(rec, 1, 64, f) != 64 || memcmp(rec, "EEXTEND", 8)) {
        fseek(f, pos, SEEK_SET);
        break;
      }
      uint64_t ext = u64(rec + 8);
      if (ext < off || ext >= off + 4096 || (ext & 255) ||
          fread(src + ext - off, 1, 256, f) != 256)
        goto out;
      chunks |= 1U << ((ext - off) / 256);
    }
    struct sgx_enclave_add_page add = {(uint64_t)e->base + off, (uint64_t)src,
                                       (uint64_t)si, chunks};
    if ((ret = ioctl(e->fd, SGX_IOC_ENCLAVE_ADD_PAGE, &add))) {
      fail("EADD", ret);
      goto out;
    }
    if (flags == 0x100 && !e->tcs)
      e->tcs = (uint64_t)e->base + off;
  }
  struct sgx_enclave_init init = {(uint64_t)e->base, (uint64_t)e->sig,
                                  (uint64_t)token};
  if ((ret = ioctl(e->fd, SGX_IOC_ENCLAVE_INIT, &init))) {
    fail("EINIT", ret);
    goto out;
  }
  rc = 0;
out:
  if (f)
    fclose(f);
  free(src);
  free(si);
  free(secs);
  if (rc)
    unload(e);
  return rc;
}

extern uint64_t enter_enclave(uint64_t tcs, int64_t call, void *ms);
static uint8_t sealed_input[4096];
static uint16_t sealed_len;

static int rpc_send(uint32_t op, uint32_t arg, const void *body, size_t n) {
  uint32_t h[3] = {RPC_MAGIC, op, arg};
  if (write_exact(rpc_out_fd, h, 12))
    return -1;
  if (body && n && write_exact(rpc_out_fd, body, n))
    return -1;
  return 0;
}

uint64_t handle_ocall(uint64_t index, void *ms) {
  uint8_t *p = ms;
  switch (index) {
  case 0:
  case 1: {
    void *buf = (void *)u64(p + 16);
    uint64_t count = u64(p + 24);
    if (!buf || count > 65536) {
      set32(ms, -1);
      return 0;
    }
    if (rpc_send((uint32_t)index, (uint32_t)count, index == 1 ? buf : NULL,
                 index == 1 ? (size_t)count : 0))
      return 1;
    int64_t res;
    if (read_exact(rpc_in_fd, &res, 8))
      return 1;
    if (index == 0 && res > 0 &&
        ((uint64_t)res > count || read_exact(rpc_in_fd, buf, (size_t)res)))
      return 1;
    set32(ms, (uint32_t)res);
    return 0;
  }
  case 2:
  case 3:
  case 8:
    set32(ms, 0);
    return 0;
  case 4:
  case 5:
  case 10:
  case 12:
  case 13:
    return 0;
  case 6: {
    uint16_t cap;
    memcpy(&cap, p + 16, 2);
    void *out = (void *)u64(p + 8), *outlen = (void *)u64(p + 24);
    if (!out || !outlen || !sealed_len || cap < sealed_len) {
      set32(ms, -1);
      return 0;
    }
    memcpy(out, sealed_input, sealed_len);
    memcpy(outlen, &sealed_len, 2);
    set32(ms, 0);
    return 0;
  }
  case 7:
    set32(ms, -1);
    return 0;
  case 9:
    return rpc_send(4, u32(ms), NULL, 0) ? 1 : 0;
  case 11:
    return ms ? 1 : 0;
  case 14: {
    const char *msg = (void *)u64(p + 32);
    if (msg) {
      size_t len = strnlen(msg, 240);
      fprintf(stderr, "Goodix log: %.*s\n", (int)len, msg);
      if (daemon_mode && len > 0)
        (void)rpc_send(6, (uint32_t)len, msg, len);
    }
    return 0;
  }
  default:
    fprintf(stderr, "Unsupported ocall index=%lu\n", index);
    return 1;
  }
}

static int initialize(struct enclave *e) {
  uint8_t features[256] = {0};
  set64(features, 0x267ff);
  set64(features + 16, 1ULL << 63);
  return enter_enclave(e->tcs, -1, features) ? -1 : 0;
}

static int generate_token(const char *le_sgxs, const char *le_sig,
                          const char *cert_path, const char *wbdi_sig,
                          uint8_t token[304]) {
  static const uint8_t signer[32] = {
      0x2f, 0xe0, 0x2f, 0x62, 0xd2, 0xe4, 0x4e, 0x51, 0x47, 0x44, 0x30,
      0x63, 0x28, 0x39, 0xbd, 0xb7, 0xc9, 0x05, 0xbc, 0xba, 0xe1, 0x48,
      0x3b, 0x91, 0x12, 0x59, 0xd4, 0xf2, 0x67, 0x9d, 0x22, 0xc2};
  uint8_t zero[304] = {0}, cert[65536], sig[1808];
  size_t cert_len = 0;
  struct enclave e = {0};
  if (load(le_sgxs, le_sig, zero, &e) || initialize(&e) ||
      read_file(cert_path, cert, 248, sizeof(cert), &cert_len) ||
      read_file(wbdi_sig, sig, 1808, 1808, NULL)) {
    unload(&e);
    return -1;
  }
  struct {
    uint64_t retval;
    void *cert;
    uint32_t len, pad;
  } reg = {0, cert, (uint32_t)cert_len, 0};
  if (enter_enclave(e.tcs, 1, &reg) || reg.retval) {
    unload(&e);
    return -1;
  }
  memset(token, 0, 304);
  struct {
    uint64_t retval;
    void *measurement, *signer, *attributes, *token;
  } req = {0, sig + 960, (void *)signer, sig + 928, token};
  int rc =
      (enter_enclave(e.tcs, 0, &req) || req.retval || u32(token) != 1) ? -1 : 0;
  unload(&e);
  return rc;
}

static int load_wbdi_cached(const char *le_sgxs, const char *le_sig,
                            const char *cert_path, const char *wbdi_sig,
                            const char *wbdi_sgxs, uint8_t token[304],
                            int *has_token, int persist_file,
                            struct enclave *e) {
  if (!*has_token && persist_file &&
      read_file(TOKEN_CACHE_PATH, token, 304, 304, NULL) == 0 &&
      u32(token) == 1)
    *has_token = 1;
  if (*has_token) {
    if (load(wbdi_sgxs, wbdi_sig, token, e) == 0)
      return 0;
    *has_token = 0;
  }
  if (generate_token(le_sgxs, le_sig, cert_path, wbdi_sig, token) != 0)
    return -1;
  *has_token = 1;
  if (persist_file)
    save_token_file(token);
  return load(wbdi_sgxs, wbdi_sig, token, e);
}

static int preload_standby(const char *const paths[5], uint8_t token[304],
                           int *has_token, int persist_file,
                           struct enclave *standby) {
  if (standby->fd > 0)
    return 0;
  if (load_wbdi_cached(paths[0], paths[1], paths[2], paths[3], paths[4], token,
                       has_token, persist_file, standby) ||
      initialize(standby)) {
    unload(standby);
    return -1;
  }
  return 0;
}

static uint32_t daemon_status(const char *const paths[5], int has_token,
                              const struct enclave *standby) {
  uint32_t st = STATUS_TOKEN_RPC;
  if (access("/dev/isgx", R_OK | W_OK) == 0)
    st |= STATUS_ISGX;
  if (access(paths[4], R_OK) == 0)
    st |= STATUS_WBDI;
  if (has_token)
    st |= STATUS_TOKEN;
  if (standby && standby->fd > 0)
    st |= STATUS_STANDBY;
  return st;
}

static int run_capture(const char *const paths[5], uint8_t token[304],
                       int *has_token, int persist_file,
                       struct enclave *standby) {
  struct enclave e = {0};
  if (standby && standby->fd > 0) {
    e = *standby;
    memset(standby, 0, sizeof(*standby));
  } else if (load_wbdi_cached(paths[0], paths[1], paths[2], paths[3], paths[4],
                              token, has_token, persist_file, &e) ||
             initialize(&e)) {
    unload(&e);
    return 1;
  }
  uint16_t image_len = 10240, nav_len = 3200;
  uint32_t sensor = 12;
  struct {
    uint64_t retval;
    void *image_len, *nav_len, *sensor;
    uint32_t retry, max;
  } buffers = {0, &image_len, &nav_len, &sensor, 0, 1};
  struct {
    uint32_t retval, loglevel;
  } tls = {0, 7};
  if (enter_enclave(e.tcs, 2, &buffers) || buffers.retval ||
      enter_enclave(e.tcs, 0x27, &tls) || tls.retval) {
    unload(&e);
    return 1;
  }
  if (rpc_send(2, 0, NULL, 0)) {
    unload(&e);
    return 1;
  }
  int64_t ack;
  if (read_exact(rpc_in_fd, &ack, 8) || ack) {
    unload(&e);
    return 1;
  }
  uint32_t handshake = 0;
  uint64_t status = enter_enclave(e.tcs, 0x29, &handshake);
  if (!status && (int32_t)handshake >= 0) {
    uint8_t image[10560] = {0};
    struct {
      void *image;
      uint16_t length;
    } get = {image, sizeof(image)};
    if (!enter_enclave(e.tcs, 0x15, &get))
      (void)rpc_send(5, sizeof(image), image, sizeof(image));
  }
  (void)rpc_send(3, handshake, NULL, 0);
  unload(&e);
  return status ? 1 : 0;
}

static int run_daemon(const char *dev_path, const char *const paths[5]) {
  daemon_mode = 1;
  uint8_t token[304] = {0};
  int has_token = 0;
  struct enclave standby = {0};

  sigset_t io_set;
  sigemptyset(&io_set);
  sigaddset(&io_set, SIGIO);
  sigprocmask(SIG_BLOCK, &io_set, NULL);
  signal(SIGPIPE, SIG_IGN);

  int fd = open(dev_path, O_RDWR | O_CLOEXEC);
  if (fd < 0)
    return fail("open virtio-serial", -1);
  fcntl(fd, F_SETOWN, getpid());
  int flags = fcntl(fd, F_GETFL, 0);
  if (flags >= 0)
    fcntl(fd, F_SETFL, flags | FASYNC);
  rpc_in_fd = fd;
  rpc_out_fd = fd;

  for (;;) {
    struct pollfd pfd = {.fd = fd, .events = POLLIN};
    int pr = poll(&pfd, 1, 1000);
    if (pr < 0) {
      if (errno == EINTR)
        continue;
      break;
    }
    if (pr == 0)
      continue;
    if ((pfd.revents & POLLHUP) && !(pfd.revents & POLLIN)) {
      struct timespec zero = {0, 0};
      while (sigtimedwait(&io_set, NULL, &zero) > 0) {
      }
      struct timespec ts = {0, 250000000};
      if (sigtimedwait(&io_set, NULL, &ts) > 0) {
        struct pollfd chk = {.fd = fd, .events = POLLIN};
        if (poll(&chk, 1, 0) > 0 && (chk.revents & POLLHUP) &&
            !(chk.revents & POLLIN)) {
          struct timespec nap = {0, 50000000};
          nanosleep(&nap, NULL);
        }
      }
      continue;
    }
    if (!(pfd.revents & POLLIN)) {
      struct timespec nap = {0, 50000000};
      nanosleep(&nap, NULL);
      continue;
    }

    uint32_t cmd = 0;
    if (read_exact(fd, &cmd, 4) != 0) {
      struct timespec nap = {0, 50000000};
      nanosleep(&nap, NULL);
      continue;
    }
    if (cmd == CMD_PING) {
      uint32_t rep[2] = {CMD_PONG, daemon_status(paths, has_token, &standby)};
      (void)write_exact(fd, rep, sizeof(rep));
    } else if (cmd == CMD_STOK) {
      uint8_t incoming[304] = {0};
      if (read_exact(fd, incoming, sizeof(incoming)) != 0)
        continue;
      unload(&standby);
      if (u32(incoming) == 1) {
        memcpy(token, incoming, sizeof(token));
        has_token = 1;
      } else {
        has_token = 0;
      }
      (void)preload_standby(paths, token, &has_token, 0, &standby);
      uint32_t rep[2] = {CMD_PONG, daemon_status(paths, has_token, &standby)};
      (void)write_exact(fd, rep, sizeof(rep));
    } else if (cmd == CMD_GTOK) {
      if (!has_token)
        (void)preload_standby(paths, token, &has_token, 0, &standby);
      uint32_t len = has_token ? 304U : 0U;
      uint32_t rep[2] = {CMD_GTOK, len};
      if (write_exact(fd, rep, sizeof(rep)) == 0 && len > 0)
        (void)write_exact(fd, token, len);
    } else if (cmd == CMD_CAPR) {
      uint32_t len = 0;
      if (read_exact(fd, &len, 4) != 0 || len != 885)
        continue;
      if (read_exact(fd, sealed_input, 885) != 0)
        continue;
      sealed_len = 885;
      (void)run_capture(paths, token, &has_token, 0, &standby);
      memset(sealed_input, 0, sizeof(sealed_input));
      sealed_len = 0;
      if (has_token)
        (void)preload_standby(paths, token, &has_token, 0, &standby);
    }
  }
  unload(&standby);
  close(fd);
  return 1;
}

int main(int argc, char **argv) {
  struct rlimit core = {0, 0};
  setrlimit(RLIMIT_CORE, &core);
  mlock(sealed_input, sizeof(sealed_input));
  setvbuf(stderr, NULL, _IONBF, 0);

  if (argc == 8 && strcmp(argv[1], "--daemon") == 0) {
    const char *paths[5] = {argv[3], argv[4], argv[5], argv[6], argv[7]};
    return run_daemon(argv[2], paths);
  }
  if (argc != 6)
    return 2;
  if (read_exact(STDIN_FILENO, sealed_input, 885) != 0)
    return 1;
  sealed_len = 885;
  uint8_t token[304] = {0};
  int has_token = 0;
  const char *paths[5] = {argv[1], argv[2], argv[3], argv[4], argv[5]};
  int rc = run_capture(paths, token, &has_token, 1, NULL);
  memset(sealed_input, 0, sizeof(sealed_input));
  return rc;
}
