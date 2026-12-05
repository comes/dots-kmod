// SPDX-License-Identifier: GPL-2.0
// Thin kernel ABI glue for the dotsfb display driver.
// All display, websocket and pixel logic lives in Rust (src/lib.rs).

#include <linux/module.h>
#include <linux/kernel.h>
#include <linux/fb.h>
#include <linux/vmalloc.h>
#include <linux/mm.h>
#include <linux/miscdevice.h>
#include <linux/fs.h>
#include <linux/kthread.h>
#include <linux/delay.h>
#include <linux/net.h>
#include <linux/socket.h>
#include <linux/in.h>
#include <net/net_namespace.h>
#include <linux/uaccess.h>
#include <linux/ioctl.h>
#include <linux/mutex.h>
#include <linux/slab.h>
#include <linux/string.h>

#define DOTS_W 320
#define DOTS_H 240
#define DOTS_BPP 32


extern int dots_core_thread(void *arg);

static struct fb_info *dots_info;
static void *dots_vbuf;
static struct socket *dots_sock;
static struct task_struct *dots_task;
static int dots_gen;
static DEFINE_MUTEX(dots_net_lock);
static u32 dots_palette[16];

static int dots_setcolreg(unsigned regno, unsigned red, unsigned green,
			  unsigned blue, unsigned transp,
			  struct fb_info *info)
{
	if (regno < 16) {
		dots_palette[regno] =
			((red & 0xff00) << 8) | (green & 0xff00) | (blue >> 8);
	}
	return 0;
}

static int dots_mmap(struct fb_info *info, struct vm_area_struct *vma)
{
	unsigned long size = vma->vm_end - vma->vm_start;
	unsigned long off = vma->vm_pgoff << PAGE_SHIFT;
	unsigned long pfn;

	if (off + size > (unsigned long)DOTS_W * DOTS_H * (DOTS_BPP / 8))
		return -EINVAL;
	pfn = virt_to_pfn(dots_vbuf) + vma->vm_pgoff;
	return remap_pfn_range(vma, vma->vm_start, pfn, size, vma->vm_page_prot);
}

static const struct fb_ops dots_fb_ops = {
	.fb_mmap = dots_mmap,
	.owner = THIS_MODULE,
	.fb_read = fb_sys_read,
	.fb_write = fb_sys_write,
	.fb_fillrect = sys_fillrect,
	.fb_copyarea = sys_copyarea,
	.fb_imageblit = sys_imageblit,
	.fb_setcolreg = dots_setcolreg,
};

/* ---- plain TCP to the local TLS relay ---- */

int dots_net_connect(void)
{
	struct socket *sock = NULL;
	struct sockaddr_in addr;
	struct socket *old;
	int ret;

	ret = sock_create_kern(&init_net, AF_INET, SOCK_STREAM, 0, &sock);
	if (ret)
		return ret;
	memset(&addr, 0, sizeof(addr));
	addr.sin_family = AF_INET;
	addr.sin_port = htons(9100);
	addr.sin_addr.s_addr = htonl(0x0A000202); /* 10.0.2.2, the host side */
	ret = kernel_connect(sock, (struct sockaddr *)&addr, sizeof(addr), 0);
	if (ret) {
		sock_release(sock);
		return ret;
	}
	mutex_lock(&dots_net_lock);
	old = dots_sock;
	dots_sock = sock;
	dots_gen++;
	mutex_unlock(&dots_net_lock);
	if (old)
		sock_release(old);
	return 0;
}

int dots_net_gen(void)
{
	return dots_gen;
}

int dots_net_ready(void)
{
	return dots_sock != NULL;
}

int dots_net_send(const void *buf, size_t len)
{
	struct kvec iov = { .iov_base = (void *)buf, .iov_len = len };
	struct msghdr msg = { .msg_flags = 0 };
	int ret;

	mutex_lock(&dots_net_lock);
	if (!dots_sock) {
		mutex_unlock(&dots_net_lock);
		return -ENOTCONN;
	}
	ret = kernel_sendmsg(dots_sock, &msg, &iov, 1, len);
	mutex_unlock(&dots_net_lock);
	if (ret < 0)
		pr_info("dotsfb: send error %d\n", ret);
	return ret;
}

int dots_net_recv(void *buf, size_t len)
{
	struct kvec iov = { .iov_base = buf, .iov_len = len };
	struct msghdr msg = { .msg_flags = MSG_DONTWAIT };
	int ret;

	mutex_lock(&dots_net_lock);
	if (!dots_sock) {
		mutex_unlock(&dots_net_lock);
		return -ENOTCONN;
	}
	ret = kernel_recvmsg(dots_sock, &msg, &iov, 1, len, MSG_DONTWAIT);
	mutex_unlock(&dots_net_lock);
	if (ret < 0 && ret != -EAGAIN)
		pr_info("dotsfb: recv ret %d\n", ret);

	return ret;
}

void dots_net_drop(void)
{
	struct socket *old;

	mutex_lock(&dots_net_lock);
	old = dots_sock;
	dots_sock = NULL;
	mutex_unlock(&dots_net_lock);
	if (old)
		sock_release(old);
}

/* ---- helpers used by Rust ---- */

void *dots_fb_ptr(void)
{
	return dots_vbuf;
}

int dots_should_stop(void)
{
	return kthread_should_stop();
}

void dots_msleep(unsigned int ms)
{
	msleep(ms);
}

void dots_log(const unsigned char *msg, size_t len)
{
	printk(KERN_INFO "dotsfb: %.*s\n", (int)len, msg);
}

static int __init dots_init(void)
{
	int ret;

	dots_vbuf = alloc_pages_exact(DOTS_W * DOTS_H * (DOTS_BPP / 8),
				      GFP_KERNEL | __GFP_ZERO);
	if (!dots_vbuf)
		return -ENOMEM;

	dots_info = framebuffer_alloc(0, NULL);
	if (!dots_info) {
		free_pages_exact(dots_vbuf, DOTS_W * DOTS_H * (DOTS_BPP / 8));
		return -ENOMEM;
	}

	strscpy(dots_info->fix.id, "dotsfb", sizeof(dots_info->fix.id));
	dots_info->fix.smem_len = DOTS_W * DOTS_H * (DOTS_BPP / 8);
	dots_info->fix.type = FB_TYPE_PACKED_PIXELS;
	dots_info->fix.visual = FB_VISUAL_TRUECOLOR;
	dots_info->fix.line_length = DOTS_W * (DOTS_BPP / 8);
	dots_info->fix.accel = FB_ACCEL_NONE;

	dots_info->var.xres = DOTS_W;
	dots_info->var.yres = DOTS_H;
	dots_info->var.xres_virtual = DOTS_W;
	dots_info->var.yres_virtual = DOTS_H;
	dots_info->var.bits_per_pixel = DOTS_BPP;
	dots_info->var.red.offset = 16;
	dots_info->var.red.length = 8;
	dots_info->var.green.offset = 8;
	dots_info->var.green.length = 8;
	dots_info->var.blue.offset = 0;
	dots_info->var.blue.length = 8;
	dots_info->var.transp.offset = 24;
	dots_info->var.transp.length = 8;
	dots_info->var.activate = FB_ACTIVATE_NOW;
	dots_info->var.vmode = FB_VMODE_NONINTERLACED;

	dots_info->screen_buffer = dots_vbuf;
	dots_info->screen_base = dots_vbuf;
	dots_info->pseudo_palette = dots_palette;
	dots_info->fbops = &dots_fb_ops;
	dots_info->flags = FBINFO_VIRTFB;

	ret = fb_alloc_cmap(&dots_info->cmap, 256, 0);
	if (ret)
		goto err_fb;

	ret = register_framebuffer(dots_info);
	if (ret)
		goto err_cmap;

	dots_task = kthread_run(dots_core_thread, NULL, "dotsfb");
	if (IS_ERR(dots_task)) {
		ret = PTR_ERR(dots_task);
		dots_task = NULL;
		goto err_unregister;
	}

	pr_info("dotsfb: %dx%d framebuffer registered\n", DOTS_W, DOTS_H);
	return 0;

err_unregister:
	unregister_framebuffer(dots_info);
err_cmap:
	fb_dealloc_cmap(&dots_info->cmap);
err_fb:
	framebuffer_release(dots_info);
	free_pages_exact(dots_vbuf, DOTS_W * DOTS_H * (DOTS_BPP / 8));
	return ret;
}

static void __exit dots_exit(void)
{
	if (dots_task)
		kthread_stop(dots_task);
	dots_net_drop();
	unregister_framebuffer(dots_info);
	fb_dealloc_cmap(&dots_info->cmap);
	framebuffer_release(dots_info);
	free_pages_exact(dots_vbuf, DOTS_W * DOTS_H * (DOTS_BPP / 8));
	pr_info("dotsfb: unloaded\n");
}

module_init(dots_init);
module_exit(dots_exit);

MODULE_LICENSE("GPL");
MODULE_DESCRIPTION("Direct framebuffer to dots.spatie.be");
MODULE_AUTHOR("dots-defender");
