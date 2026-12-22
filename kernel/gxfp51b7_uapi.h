/* SPDX-License-Identifier: GPL-2.0-only OR LGPL-3.0-or-later */
/* Userspace ABI for the unified GXFP51B7 ACPI/EC fingerprint transport. */
#ifndef _GXFP51B7_UAPI_H
#define _GXFP51B7_UAPI_H

#ifdef __KERNEL__
#include <linux/ioctl.h>
#include <linux/types.h>
#else
#include <stdint.h>
#include <sys/ioctl.h>
typedef uint32_t __u32;
typedef uint64_t __u64;
#endif

#define GXFP51B7_MAILBOX_SIZE 0x8000U
#define GXFP51B7_TX_MAX_SIZE 0x1000U
#define GXFP51B7_SEALED_SIZE 885U

struct gxfp51b7_mailbox_xfer {
  __u32 offset;
  __u32 length;
  __u64 data;
};

#define GXFP51B7_IOC_MAGIC 'G'
#define GXFP51B7_IOC_MAILBOX_READ                                              \
  _IOWR(GXFP51B7_IOC_MAGIC, 1, struct gxfp51b7_mailbox_xfer)
#define GXFP51B7_IOC_MAILBOX_SEND                                              \
  _IOW(GXFP51B7_IOC_MAGIC, 2, struct gxfp51b7_mailbox_xfer)

#endif /* _GXFP51B7_UAPI_H */
