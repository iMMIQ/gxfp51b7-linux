// SPDX-License-Identifier: GPL-2.0-only
#ifndef GXFP_TRANSPORT_PROTOCOL_H
#define GXFP_TRANSPORT_PROTOCOL_H

#ifdef __KERNEL__
#include <linux/types.h>
#else
#include <stdbool.h>
#include <stddef.h>
#endif

#define GXFP_TRANSPORT_TX_SIZE 0x1000

static inline size_t packet_length(const unsigned char *header,
                                   size_t capacity) {
  size_t length =
      (size_t)((unsigned int)header[1] | ((unsigned int)header[2] << 8)) + 4;
  if ((header[0] != 0xa0 && header[0] != 0xb0) || length > capacity ||
      length < (header[0] == 0xa0 ? 8 : 9) ||
      (unsigned char)(header[0] + header[1] + header[2]) != header[3])
    return 0;
  return length;
}
static inline bool allowed_tx(const unsigned char *p, size_t length) {
  size_t i;
  unsigned char sum = 0;
  if (length < 4 || packet_length(p, GXFP_TRANSPORT_TX_SIZE) != length)
    return false;
  if (p[0] == 0xb0)
    return true;
  if ((size_t)((unsigned int)p[5] | ((unsigned int)p[6] << 8)) + 7 != length)
    return false;
  for (i = 4; i < length; i++)
    sum += p[i];
  if (sum != 0xaa)
    return false;
  return (p[4] == 0xd0 && length == 10 && p[7] == 0 && p[8] == 0) ||
         (p[4] == 0x20 && length == 10 && p[7] == 1 && p[8] == 0) ||
         (p[4] == 0x90 && length == 264);
}
#endif
