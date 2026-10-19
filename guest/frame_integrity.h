// SPDX-License-Identifier: LGPL-3.0-or-later
#ifndef GXFP_FRAME_INTEGRITY_H
#define GXFP_FRAME_INTEGRITY_H
#include <stdint.h>
#include <string.h>

// These are original-enclave diagnostics, never host-computed image checks.
static inline uint32_t frame_log_flags(const char *message) {
  char text[241];
  size_t length = strnlen(message, 240);
  memcpy(text, message, length);
  text[length] = 0;
  uint32_t flags = 0;
  if (strstr(text, "data_from_device_ecall crc check ok"))
    flags |= 1;
  if (strstr(text, "0x7180") || strstr(text, "Invalid MAC"))
    flags |= 2;
  if (strstr(text, "crc check failed"))
    flags |= 4;
  if (strstr(text, "check sum error"))
    flags |= 8;
  return flags;
}
#endif
