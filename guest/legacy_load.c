// SPDX-License-Identifier: LGPL-3.0-or-later
// Userspace SGXS loading through Intel's unmodified legacy driver (guest only).
#define _GNU_SOURCE
#include "sgx_user.h"
#include <errno.h>
#include <fcntl.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/ioctl.h>
#include <sys/mman.h>
#include <sys/resource.h>
#include <unistd.h>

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
  FILE *f = fopen(image, "rb");
  e->sig = aligned(4096);
  if (!f || read_file(signature, e->sig, 1808, 1808, NULL))
    return fail("open/read sig", -1);
  if (fread(rec, 1, 64, f) != 64 || memcmp(rec, "ECREATE", 8))
    return -1;
  e->size = u64(rec + 12);
  if (e->size < 8192 || e->size > 0x8000000 || (e->size & (e->size - 1)))
    return -1;
  if ((e->fd = open("/dev/isgx", O_RDWR)) < 0)
    return fail("open isgx", -1);
  e->base = mmap(NULL, e->size, PROT_READ | PROT_WRITE | PROT_EXEC, MAP_SHARED,
                 e->fd, 0);
  if (e->base == MAP_FAILED)
    return fail("mmap", -1);
  set64(secs, e->size);
  set64(secs + 8, (uint64_t)e->base);
  set32(secs + 16, u32(rec + 8));
  set32(secs + 20, u32(e->sig + 900));
  memcpy(secs + 48, e->sig + 928, 16);
  struct sgx_enclave_create create = {(uint64_t)secs};
  int ret = ioctl(e->fd, SGX_IOC_ENCLAVE_CREATE, &create);
  if (ret)
    return fail("ECREATE", ret);
  while (fread(rec, 1, 64, f) == 64) {
    if (memcmp(rec, "EADD\0\0\0", 8))
      return fail("bad SGXS record", -1);
    uint64_t off = u64(rec + 8), flags = u64(rec + 16);
    unsigned short chunks = 0;
    if (off >= e->size || (off & 4095))
      return -1;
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
        return -1;
      chunks |= 1U << ((ext - off) / 256);
    }
    struct sgx_enclave_add_page add = {(uint64_t)e->base + off, (uint64_t)src,
                                       (uint64_t)si, chunks};
    if ((ret = ioctl(e->fd, SGX_IOC_ENCLAVE_ADD_PAGE, &add)))
      return fail("EADD", ret);
    if (flags == 0x100 && !e->tcs)
      e->tcs = (uint64_t)e->base + off;
  }
  fclose(f);
  struct sgx_enclave_init init = {(uint64_t)e->base, (uint64_t)e->sig,
                                  (uint64_t)token};
  if ((ret = ioctl(e->fd, SGX_IOC_ENCLAVE_INIT, &init)))
    return fail("EINIT", ret);
  free(src);
  free(si);
  free(secs);
  return 0;
}

extern uint64_t enter_enclave(uint64_t tcs, int64_t call, void *ms);
static uint8_t sealed_input[4096];
static uint16_t sealed_len;

static void rpc_send(uint32_t op, uint32_t arg, const void *body, size_t n) {
  uint32_t h[3] = {0x43505247, op, arg};
  fwrite(h, 1, 12, stdout);
  if (body && n)
    fwrite(body, 1, n, stdout);
  fflush(stdout);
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
    uint32_t h[3] = {0x43505247, (uint32_t)index, (uint32_t)count};
    if (fwrite(h, 1, 12, stdout) != 12 ||
        (index == 1 && fwrite(buf, 1, count, stdout) != count))
      return 1;
    fflush(stdout);
    int64_t res;
    if (fread(&res, 1, 8, stdin) != 8)
      return 1;
    if (index == 0 && res > 0 &&
        ((uint64_t)res > count ||
         fread(buf, 1, (size_t)res, stdin) != (size_t)res))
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
    rpc_send(4, u32(ms), NULL, 0);
    return 0;
  case 11:
    return ms ? 1 : 0;
  case 14: {
    const char *msg = (void *)u64(p + 32);
    if (msg)
      fprintf(stderr, "Goodix log: %.240s\n", msg);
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

int main(int argc, char **argv) {
  struct rlimit core = {0, 0};
  setrlimit(RLIMIT_CORE, &core);
  sealed_len = (uint16_t)fread(sealed_input, 1, 885, stdin);
  mlock(sealed_input, sizeof(sealed_input));
  setvbuf(stdout, NULL, _IONBF, 0);
  setvbuf(stderr, NULL, _IONBF, 0);
  if (argc != 6)
    return 2;

  uint8_t token[304] = {0}, cert[65536], sig[1808];
  size_t cert_len = 0;
  struct enclave e = {0};
  if (load(argv[1], argv[2], token, &e) || initialize(&e) ||
      read_file(argv[3], cert, 248, sizeof(cert), &cert_len) ||
      read_file(argv[4], sig, 1808, 1808, NULL))
    return 1;

  struct {
    uint64_t retval;
    void *cert;
    uint32_t len, pad;
  } reg = {0, cert, (uint32_t)cert_len, 0};
  if (enter_enclave(e.tcs, 1, &reg) || reg.retval)
    return 1;

  static const uint8_t signer[32] = {
      0x2f, 0xe0, 0x2f, 0x62, 0xd2, 0xe4, 0x4e, 0x51, 0x47, 0x44, 0x30,
      0x63, 0x28, 0x39, 0xbd, 0xb7, 0xc9, 0x05, 0xbc, 0xba, 0xe1, 0x48,
      0x3b, 0x91, 0x12, 0x59, 0xd4, 0xf2, 0x67, 0x9d, 0x22, 0xc2};
  struct {
    uint64_t retval;
    void *measurement, *signer, *attributes, *token;
  } req = {0, sig + 960, (void *)signer, sig + 928, token};
  if (enter_enclave(e.tcs, 0, &req) || req.retval || u32(token) != 1)
    return 1;
  unload(&e);

  if (load(argv[5], argv[4], token, &e) || initialize(&e))
    return 1;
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
      enter_enclave(e.tcs, 0x27, &tls) || tls.retval)
    return 1;

  rpc_send(2, 0, NULL, 0);
  int64_t ack;
  if (fread(&ack, 1, 8, stdin) != 8 || ack)
    return 1;
  uint32_t handshake = 0;
  uint64_t status = enter_enclave(e.tcs, 0x29, &handshake);
  if (!status && (int32_t)handshake >= 0) {
    uint8_t image[10560] = {0};
    struct {
      void *image;
      uint16_t length;
    } get = {image, sizeof(image)};
    if (!enter_enclave(e.tcs, 0x15, &get))
      rpc_send(5, sizeof(image), image, sizeof(image));
  }
  rpc_send(3, handshake, NULL, 0);
  unload(&e);
  return status ? 1 : 0;
}
