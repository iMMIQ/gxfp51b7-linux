// SPDX-License-Identifier: GPL-2.0-only
#include "transport_protocol.h"
#include <assert.h>
#include <stdbool.h>
#include <stddef.h>
#include <string.h>

static void envelope(unsigned char *p, unsigned char kind, size_t payload) {
  p[0] = kind;
  p[1] = payload;
  p[2] = payload >> 8;
  p[3] = p[0] + p[1] + p[2];
}
static void command(unsigned char *p, unsigned char code, size_t payload) {
  size_t length = payload + 8;
  unsigned char sum = 0;
  memset(p, 0, length);
  envelope(p, 0xa0, payload + 4);
  p[4] = code;
  p[5] = payload + 1;
  p[6] = (payload + 1) >> 8;
  for (size_t i = 4; i < length - 1; i++)
    sum += p[i];
  p[length - 1] = 0xaa - sum;
}
int main(void) {
  unsigned char p[4096] = {0};
  envelope(p, 0xb0, 10602);
  assert(packet_length(p, 0x7000) == 10606);
  envelope(p, 0xb0, 65535);
  assert(packet_length(p, 0x7000) == 0);
  envelope(p, 0xb0, 4);
  assert(packet_length(p, 0x7000) == 0);
  envelope(p, 0xb0, 4092);
  assert(allowed_tx(p, sizeof(p)));
  p[3] ^= 1;
  assert(!allowed_tx(p, sizeof(p)));
  for (unsigned int code = 0; code < 256; code++) {
    command(p, code, 2);
    assert(allowed_tx(p, 10) == (code == 0xd0));
  }
  const unsigned char capture[] = {0xa0, 6, 0, 0xa6, 0x20, 3, 0, 1, 0, 0x86};
  assert(allowed_tx(capture, sizeof(capture)));
  command(p, 0x90, 256);
  assert(allowed_tx(p, 264));
  for (size_t i = 0; i < 264; i++) {
    p[i] ^= 1;
    assert(!allowed_tx(p, 264));
    p[i] ^= 1;
  }
  command(p, 0x90, 255);
  assert(!allowed_tx(p, 263));
  assert(!allowed_tx(p, 0));
  return 0;
}
