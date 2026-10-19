// SPDX-License-Identifier: LGPL-3.0-or-later
#define _POSIX_C_SOURCE 200809L
#include "frame_integrity.h"
#include <assert.h>

int main(void) {
  uint32_t first = frame_log_flags("data_from_device_ecall crc check ok");
  assert(first == 1);
  uint32_t next = frame_log_flags("enter => tls_read_ecall");
  assert(next == 0); // No success inherited from the previous frame.
  next |= frame_log_flags("data_from_device_ecall check sum error");
  next |= frame_log_flags("data_from_device_ecall crc check ok");
  assert(next != 1);
  assert(frame_log_flags("TLS failure 0x7180") == 2);
  assert(frame_log_flags("Invalid MAC") == 2);
  assert(frame_log_flags("data_from_device_ecall crc check failed") == 4);
  char unterminated[240];
  memset(unterminated, 'x', sizeof(unterminated));
  assert(frame_log_flags(unterminated) == 0);
  return 0;
}
