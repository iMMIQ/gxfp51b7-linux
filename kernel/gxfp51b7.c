// SPDX-License-Identifier: GPL-2.0-only OR LGPL-3.0-or-later
// Unified root-only ACPI/EC transport driver for HUAWEI MACHC-WAX9 (GXFP51B7).
// Replaces both /dev/goodix_bios_sealed and /dev/mem + /proc/acpi/call.
#include "gxfp51b7_uapi.h"
#include <linux/acpi.h>
#include <linux/capability.h>
#include <linux/dmi.h>
#include <linux/fs.h>
#include <linux/io.h>
#include <linux/miscdevice.h>
#include <linux/mm.h>
#include <linux/module.h>
#include <linux/mutex.h>
#include <linux/platform_device.h>
#include <linux/slab.h>
#include <linux/uaccess.h>
#include <linux/unaligned.h>

#define GXFP51B7_MAILBOX_ADDR 0x40200000ULL

static const guid_t gxfp51b7_dsm_guid = GUID_INIT(
    0xcc58b68a, 0x4479, 0x4893, 0xa8, 0xbb, 0x96, 0x12, 0x09, 0xdb, 0x59, 0xe5);

struct gxfp51b7_dev {
  struct device *dev;
  acpi_handle handle;
  void __iomem *mmio;
  u8 *rx_buf;
  struct mutex lock;
  struct miscdevice misc;
};

static void gxfp51b7_free_rx_buf(void *data) { kvfree(data); }

static int gxfp51b7_open(struct inode *inode, struct file *file) {
  (void)inode;
  if (!capable(CAP_SYS_ADMIN))
    return -EPERM;
  return 0;
}

static ssize_t gxfp51b7_read(struct file *file, char __user *buf, size_t count,
                             loff_t *pos) {
  struct gxfp51b7_dev *gdev =
      container_of(file->private_data, struct gxfp51b7_dev, misc);
  union acpi_object *o;
  ssize_t ret;
  u32 len;

  if (*pos >= GXFP51B7_SEALED_SIZE)
    return 0;
  if (mutex_lock_interruptible(&gdev->lock))
    return -ERESTARTSYS;

  o = acpi_evaluate_dsm(gdev->handle, &gxfp51b7_dsm_guid, 0, 1, NULL);
  if (!o) {
    ret = -EIO;
    goto unlock;
  }
  ret = -EINVAL;
  if (o->type != ACPI_TYPE_BUFFER || o->buffer.length != 2048)
    goto free_obj;
  len = get_unaligned_be32(o->buffer.pointer);
  if (len != GXFP51B7_SEALED_SIZE ||
      get_unaligned_le16(o->buffer.pointer + 4) != 4 ||
      get_unaligned_le16(o->buffer.pointer + 6) != 2)
    goto free_obj;

  ret = simple_read_from_buffer(buf, count, pos, o->buffer.pointer + 4, len);
free_obj:
  ACPI_FREE(o);
unlock:
  mutex_unlock(&gdev->lock);
  return ret;
}

static long gxfp51b7_ioctl(struct file *file, unsigned int cmd,
                           unsigned long arg) {
  struct gxfp51b7_dev *gdev =
      container_of(file->private_data, struct gxfp51b7_dev, misc);
  struct gxfp51b7_mailbox_xfer xfer;
  u8 *kbuf;
  u32 i;
  long ret = 0;

  if (!capable(CAP_SYS_ADMIN))
    return -EPERM;
  if (copy_from_user(&xfer, (void __user *)arg, sizeof(xfer)))
    return -EFAULT;

  switch (cmd) {
  case GXFP51B7_IOC_MAILBOX_READ:
    if (!xfer.length || xfer.offset > GXFP51B7_MAILBOX_SIZE ||
        xfer.length > GXFP51B7_MAILBOX_SIZE - xfer.offset)
      return -EINVAL;
    if (mutex_lock_interruptible(&gdev->lock))
      return -ERESTARTSYS;
    for (i = 0; i < xfer.length; i++)
      gdev->rx_buf[i] = readb(gdev->mmio + xfer.offset + i);
    if (copy_to_user((void __user *)(uintptr_t)xfer.data, gdev->rx_buf,
                     xfer.length))
      ret = -EFAULT;
    mutex_unlock(&gdev->lock);
    return ret;

  case GXFP51B7_IOC_MAILBOX_SEND: {
    union acpi_object *o;
    if (xfer.offset != 0 || !xfer.length || xfer.length > GXFP51B7_TX_MAX_SIZE)
      return -EINVAL;
    kbuf = memdup_user((void __user *)(uintptr_t)xfer.data, xfer.length);
    if (IS_ERR(kbuf))
      return PTR_ERR(kbuf);
    if (mutex_lock_interruptible(&gdev->lock)) {
      kfree_sensitive(kbuf);
      return -ERESTARTSYS;
    }
    for (i = 0; i < xfer.length; i++)
      writeb(kbuf[i], gdev->mmio + i);
    wmb();
    o = acpi_evaluate_dsm(gdev->handle, &gxfp51b7_dsm_guid, 0, 2, NULL);
    mutex_unlock(&gdev->lock);
    kfree_sensitive(kbuf);
    if (!o)
      return -EIO;
    ACPI_FREE(o);
    return 0;
  }

  default:
    return -ENOTTY;
  }
}

static const struct file_operations gxfp51b7_fops = {
    .owner = THIS_MODULE,
    .open = gxfp51b7_open,
    .read = gxfp51b7_read,
    .unlocked_ioctl = gxfp51b7_ioctl,
    .llseek = noop_llseek,
};

static int gxfp51b7_probe(struct platform_device *pdev) {
  struct gxfp51b7_dev *gdev;
  struct resource *res;
  int ret;

  if (!dmi_match(DMI_SYS_VENDOR, "HUAWEI") ||
      !dmi_match(DMI_PRODUCT_NAME, "MACHC-WAX9"))
    return -ENODEV;

  res = platform_get_resource(pdev, IORESOURCE_MEM, 0);
  if (!res || res->start != GXFP51B7_MAILBOX_ADDR ||
      resource_size(res) != GXFP51B7_MAILBOX_SIZE)
    return -ENODEV;

  gdev = devm_kzalloc(&pdev->dev, sizeof(*gdev), GFP_KERNEL);
  if (!gdev)
    return -ENOMEM;

  gdev->dev = &pdev->dev;
  gdev->handle = ACPI_HANDLE(&pdev->dev);
  if (!gdev->handle)
    return -ENODEV;

  gdev->mmio = devm_ioremap_resource(&pdev->dev, res);
  if (IS_ERR(gdev->mmio)) {
    if (PTR_ERR(gdev->mmio) != -EBUSY)
      return PTR_ERR(gdev->mmio);
    gdev->mmio = devm_ioremap(&pdev->dev, res->start, resource_size(res));
    if (!gdev->mmio)
      return -ENOMEM;
  }

  gdev->rx_buf = kvzalloc(GXFP51B7_MAILBOX_SIZE, GFP_KERNEL);
  if (!gdev->rx_buf)
    return -ENOMEM;
  ret =
      devm_add_action_or_reset(&pdev->dev, gxfp51b7_free_rx_buf, gdev->rx_buf);
  if (ret)
    return ret;

  mutex_init(&gdev->lock);
  gdev->misc.minor = MISC_DYNAMIC_MINOR;
  gdev->misc.name = "gxfp51b7";
  gdev->misc.fops = &gxfp51b7_fops;
  gdev->misc.mode = 0600;
  gdev->misc.parent = &pdev->dev;

  ret = misc_register(&gdev->misc);
  if (ret)
    return ret;

  platform_set_drvdata(pdev, gdev);
  dev_info(&pdev->dev, "GXFP51B7 EC mailbox transport ready (/dev/gxfp51b7)\n");
  return 0;
}

static void gxfp51b7_remove(struct platform_device *pdev) {
  struct gxfp51b7_dev *gdev = platform_get_drvdata(pdev);
  misc_deregister(&gdev->misc);
}

static const struct acpi_device_id gxfp51b7_acpi_match[] = {
    {"GXFP51B7", 0},
    {},
};
MODULE_DEVICE_TABLE(acpi, gxfp51b7_acpi_match);

static struct platform_driver gxfp51b7_driver = {
    .probe = gxfp51b7_probe,
    .remove = gxfp51b7_remove,
    .driver =
        {
            .name = "gxfp51b7",
            .acpi_match_table = gxfp51b7_acpi_match,
        },
};
module_platform_driver(gxfp51b7_driver);

MODULE_LICENSE("GPL");
MODULE_DESCRIPTION(
    "Root-only ACPI/EC fingerprint transport for HUAWEI MACHC-WAX9 (GXFP51B7)");
