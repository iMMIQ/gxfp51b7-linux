// SPDX-License-Identifier: GPL-2.0-only
// GXFP51B7 packet transport. Cryptography and matching stay in userspace.
#include "transport_protocol.h"
#include <linux/acpi.h>
#include <linux/delay.h>
#include <linux/dmi.h>
#include <linux/fs.h>
#include <linux/gpio/consumer.h>
#include <linux/interrupt.h>
#include <linux/io.h>
#include <linux/miscdevice.h>
#include <linux/module.h>
#include <linux/mutex.h>
#include <linux/platform_device.h>
#include <linux/poll.h>
#include <linux/slab.h>
#include <linux/uaccess.h>
#include <linux/unaligned.h>

#define MAILBOX_SIZE 0x8000
#define RX_OFFSET GXFP_TRANSPORT_TX_SIZE
#define RX_SIZE (MAILBOX_SIZE - RX_OFFSET)
#define QUEUE_DEPTH 16

struct packet {
  struct list_head link;
  size_t length;
  u8 data[];
};
struct transport {
  struct device *dev;
  void __iomem *memory;
  struct gpio_desc *ack;
  struct miscdevice misc;
  struct mutex io_lock;
  struct mutex read_lock;
  spinlock_t queue_lock;
  struct list_head queue;
  wait_queue_head_t wait;
  atomic_t opened;
  unsigned int depth;
  int error;
  int irq;
};
static const guid_t guid = GUID_INIT(0xcc58b68a, 0x4479, 0x4893, 0xa8, 0xbb,
                                     0x96, 0x12, 0x09, 0xdb, 0x59, 0xe5);
static const struct acpi_gpio_params ack_gpio = {0, 0, false};
static const struct acpi_gpio_mapping gpios[] = {
    {"driver-out-gpios", &ack_gpio, 1, ACPI_GPIO_QUIRK_ONLY_GPIOIO}, {}};

static void free_packet(struct packet *p) {
  if (p) {
    memzero_explicit(p->data, p->length);
    kfree(p);
  }
}
static void clear_queue(struct transport *t) {
  struct packet *p, *next;
  unsigned long flags;
  LIST_HEAD(discard);
  spin_lock_irqsave(&t->queue_lock, flags);
  list_splice_init(&t->queue, &discard);
  t->depth = 0;
  t->error = 0;
  spin_unlock_irqrestore(&t->queue_lock, flags);
  list_for_each_entry_safe(p, next, &discard, link) {
    list_del(&p->link);
    free_packet(p);
  }
}
static irqreturn_t receive_irq(int irq, void *context) {
  struct transport *t = context;
  struct packet *p = NULL;
  unsigned long flags;
  size_t length;
  u8 header[4], after[4];
  int error = 0;

  mutex_lock(&t->io_lock);
  memcpy_fromio(header, t->memory + RX_OFFSET, sizeof(header));
  length = packet_length(header, RX_SIZE);
  if (length && atomic_read(&t->opened)) {
    p = kmalloc(struct_size(p, data, length), GFP_KERNEL);
    if (!p) {
      error = -ENOMEM;
    } else {
      p->length = length;
      memcpy_fromio(p->data, t->memory + RX_OFFSET, length);
      memcpy_fromio(after, t->memory + RX_OFFSET, sizeof(after));
      if (memcmp(header, p->data, 4) || memcmp(header, after, 4))
        error = -EIO;
    }
  } else if (!length && atomic_read(&t->opened)) {
    error = -EBADMSG;
  }
  // The original driver acknowledges invalid headers as well. The interrupt
  // is level-triggered; leaving it asserted must not create an IRQ storm.
  gpiod_set_value_cansleep(t->ack, 0);
  msleep(5);
  gpiod_set_value_cansleep(t->ack, 1);
  spin_lock_irqsave(&t->queue_lock, flags);
  if (atomic_read(&t->opened)) {
    if (error || (p && t->depth == QUEUE_DEPTH)) {
      t->error = error ? error : -EOVERFLOW;
    } else if (p && !t->error) {
      list_add_tail(&p->link, &t->queue);
      t->depth++;
      p = NULL;
    }
  }
  spin_unlock_irqrestore(&t->queue_lock, flags);
  mutex_unlock(&t->io_lock);
  free_packet(p);
  wake_up_interruptible(&t->wait);
  return IRQ_HANDLED;
}
static int open_transport(struct inode *inode, struct file *file) {
  struct transport *t =
      container_of(file->private_data, struct transport, misc);
  if (atomic_cmpxchg(&t->opened, 0, 1))
    return -EBUSY;
  mutex_lock(&t->io_lock);
  clear_queue(t);
  mutex_unlock(&t->io_lock);
  file->private_data = t;
  return nonseekable_open(inode, file);
}
static int close_transport(struct inode *inode, struct file *file) {
  struct transport *t = file->private_data;
  mutex_lock(&t->io_lock);
  atomic_set(&t->opened, 0);
  clear_queue(t);
  mutex_unlock(&t->io_lock);
  return 0;
}
static ssize_t read_transport(struct file *file, char __user *buffer,
                              size_t count, loff_t *position) {
  struct transport *t = file->private_data;
  struct packet *p = NULL;
  unsigned long flags;
  ssize_t result;
  if (mutex_lock_interruptible(&t->read_lock))
    return -ERESTARTSYS;
  spin_lock_irqsave(&t->queue_lock, flags);
  result = t->error;
  if (!result) {
    if (list_empty(&t->queue)) {
      result = -EAGAIN;
    } else {
      p = list_first_entry(&t->queue, struct packet, link);
      if (count < p->length) {
        p = NULL;
        result = -EMSGSIZE;
      } else {
        list_del(&p->link);
        t->depth--;
      }
    }
  }
  spin_unlock_irqrestore(&t->queue_lock, flags);
  if (p) {
    result =
        copy_to_user(buffer, p->data, p->length) ? -EFAULT : (ssize_t)p->length;
    if (result < 0) {
      spin_lock_irqsave(&t->queue_lock, flags);
      t->error = -EFAULT;
      spin_unlock_irqrestore(&t->queue_lock, flags);
    }
    free_packet(p);
  }
  mutex_unlock(&t->read_lock);
  return result;
}
static __poll_t poll_transport(struct file *file, poll_table *wait) {
  struct transport *t = file->private_data;
  unsigned long flags;
  __poll_t result = 0;
  poll_wait(file, &t->wait, wait);
  spin_lock_irqsave(&t->queue_lock, flags);
  if (t->error)
    result = EPOLLERR;
  else if (!list_empty(&t->queue))
    result = EPOLLIN | EPOLLRDNORM;
  spin_unlock_irqrestore(&t->queue_lock, flags);
  return result;
}
static ssize_t write_transport(struct file *file, const char __user *buffer,
                               size_t count, loff_t *position) {
  struct transport *t = file->private_data;
  union acpi_object *reply;
  unsigned long flags;
  u8 *packet;
  int error = 0;
  if (count < 4 || count > RX_OFFSET)
    return -EMSGSIZE;
  packet = memdup_user(buffer, count);
  if (IS_ERR(packet))
    return PTR_ERR(packet);
  if (!allowed_tx(packet, count)) {
    error = -EPERM;
    goto out;
  }
  if (mutex_lock_interruptible(&t->io_lock)) {
    error = -ERESTARTSYS;
    goto out;
  }
  spin_lock_irqsave(&t->queue_lock, flags);
  error = t->error;
  spin_unlock_irqrestore(&t->queue_lock, flags);
  if (error) {
    mutex_unlock(&t->io_lock);
    goto out;
  }
  memcpy_toio(t->memory, packet, count);
  wmb();
  reply = acpi_evaluate_dsm(ACPI_HANDLE(t->dev), &guid, 0, 2, NULL);
  if (!reply)
    error = -EIO;
  ACPI_FREE(reply);
  mutex_unlock(&t->io_lock);
out:
  kfree_sensitive(packet);
  return error ? error : count;
}
static const struct file_operations ops = {.owner = THIS_MODULE,
                                           .open = open_transport,
                                           .release = close_transport,
                                           .read = read_transport,
                                           .write = write_transport,
                                           .poll = poll_transport};

static int probe(struct platform_device *pdev) {
  struct device *dev = &pdev->dev;
  struct resource *resource;
  struct transport *t;
  int error;
  if (!dmi_match(DMI_SYS_VENDOR, "HUAWEI") ||
      !dmi_match(DMI_PRODUCT_NAME, "MACHC-WAX9"))
    return -ENODEV;
  resource = platform_get_resource(pdev, IORESOURCE_MEM, 0);
  if (!resource || resource->start != 0x40200000 ||
      resource_size(resource) != MAILBOX_SIZE)
    return -ENODEV;
  t = devm_kzalloc(dev, sizeof(*t), GFP_KERNEL);
  if (!t)
    return -ENOMEM;
  t->dev = dev;
  t->memory = devm_ioremap_resource(dev, resource);
  if (IS_ERR(t->memory))
    return PTR_ERR(t->memory);
  error = devm_acpi_dev_add_driver_gpios(dev, gpios);
  if (error)
    return error;
  t->ack = devm_gpiod_get(dev, "driver-out", GPIOD_OUT_HIGH);
  if (IS_ERR(t->ack))
    return PTR_ERR(t->ack);
  t->irq = platform_get_irq(pdev, 0);
  if (t->irq < 0)
    return t->irq;
  mutex_init(&t->io_lock);
  mutex_init(&t->read_lock);
  spin_lock_init(&t->queue_lock);
  INIT_LIST_HEAD(&t->queue);
  init_waitqueue_head(&t->wait);
  atomic_set(&t->opened, 0);
  error = devm_request_threaded_irq(dev, t->irq, NULL, receive_irq,
                                    IRQF_ONESHOT, dev_name(dev), t);
  if (error)
    return error;
  t->misc = (struct miscdevice){.minor = MISC_DYNAMIC_MINOR,
                                .name = "gxfp51b7",
                                .fops = &ops,
                                .parent = dev,
                                .mode = 0600};
  error = misc_register(&t->misc);
  if (error)
    return error;
  platform_set_drvdata(pdev, t);
  dev_info(dev,
           "IRQ packet transport ready (no reset/provisioning commands)\n");
  return 0;
}
static void remove_transport(struct platform_device *pdev) {
  struct transport *t = platform_get_drvdata(pdev);
  misc_deregister(&t->misc);
  devm_free_irq(&pdev->dev, t->irq, t);
  clear_queue(t);
}
static const struct acpi_device_id ids[] = {{"GXFP51B7", 0}, {}};
MODULE_DEVICE_TABLE(acpi, ids);
static struct platform_driver gxfp_transport_driver = {
    .probe = probe,
    .remove = remove_transport,
    .driver = {.name = "gxfp51b7-transport",
               .acpi_match_table = ids,
               .suppress_bind_attrs = true}};
module_platform_driver(gxfp_transport_driver);
MODULE_LICENSE("GPL");
MODULE_DESCRIPTION("Root-only GXFP51B7 IRQ packet transport with GPIO RX ACK");
