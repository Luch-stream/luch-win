// The same DLL as a Vulkan layer (VK_LAYER_LUCH_game), part of hook.cpp. Vulkan has no table of methods to put ours
// into, so the loader takes the DLL in when the game starts, only into the games Luch listed for it (vulkan.rs). At
// vkQueuePresentKHR the picture is copied, on the game's own queue right behind its frame, into a texture shared with
// Luch; Luch draws it as the encoder wants it. Without a Luch that shows (luch_start), every call only passes on.
#define VK_USE_PLATFORM_WIN32_KHR
#include <stdlib.h>
#include <string.h>
#include <vulkan/vulkan.h>
#include <vulkan/vk_layer.h>

#define KEY(h) (*(void **)(h)) // the loader's dispatch table: the same for an instance or device and what it makes
#define MAX_IMAGES 16

struct Inst { void *key; VkInstance h; PFN_vkGetInstanceProcAddr gipa; Inst *next; };

#define DEV_FNS(X) X(DestroyDevice) X(GetDeviceQueue) X(GetDeviceQueue2) X(CreateSwapchainKHR) X(DestroySwapchainKHR) \
    X(GetSwapchainImagesKHR) X(QueuePresentKHR) X(QueueSubmit) X(CreateImage) X(DestroyImage) X(AllocateMemory) \
    X(FreeMemory) X(BindImageMemory) X(GetImageMemoryRequirements) X(GetMemoryWin32HandlePropertiesKHR) \
    X(CreateSemaphore) X(DestroySemaphore) X(ImportSemaphoreWin32HandleKHR) X(CreateFence) X(DestroyFence) \
    X(ResetFences) X(GetFenceStatus) X(WaitForFences) X(CreateCommandPool) X(DestroyCommandPool) X(ResetCommandPool) \
    X(AllocateCommandBuffers) X(BeginCommandBuffer) X(EndCommandBuffer) X(CmdPipelineBarrier) X(CmdCopyImage)

struct Swap {
  VkSwapchainKHR h;
  VkFormat format;
  DXGI_FORMAT dxgi;
  bool pq, readable;
  UINT w, h_px;
  uint32_t n;
  VkImage img[MAX_IMAGES];
  VkSemaphore present[MAX_IMAGES]; // what the present waits for instead of the game's; gone with the swap chain only
  Swap *next;
};
struct Dev {
  void *key;
  VkDevice h;
  VkPhysicalDevice phys;
  Inst *inst;
  bool able;
  PFN_vkGetDeviceProcAddr gdpa;
  PFN_vkSetDeviceLoaderData set_loader;
#define X(n) PFN_vk##n n;
  DEV_FNS(X)
#undef X
  struct { VkQueue q; uint32_t family; } queues[32];
  int n_queues;
  Swap *swaps;
  Dev *next;
};
static SRWLOCK vk = SRWLOCK_INIT;
static Inst *insts;
static Dev *devs;

// What is shared with Luch, on one device and for one swap chain's shape.
static struct {
  Dev *d;
  uint32_t family;
  VkSemaphore fence; // Luch's fence
  struct { VkImage img; VkDeviceMemory mem; VkCommandPool pool; VkCommandBuffer cmd; VkFence done; bool sent; } b[SLOTS];
} V;

struct Locked { Locked() { AcquireSRWLockExclusive(&vk); } ~Locked() { ReleaseSRWLockExclusive(&vk); } };
static Inst *inst_of(void *key) { for (Inst *i = insts; i; i = i->next) if (i->key == key) return i; return 0; }
static Dev *dev_of(void *key) { for (Dev *d = devs; d; d = d->next) if (d->key == key) return d; return 0; }
static Dev *dev_locked(void *key) { Locked l; return dev_of(key); }

static DXGI_FORMAT dxgi_of(VkFormat f) {
  switch (f) {
  case VK_FORMAT_B8G8R8A8_UNORM: case VK_FORMAT_B8G8R8A8_SRGB: return DXGI_FORMAT_B8G8R8A8_UNORM;
  case VK_FORMAT_R8G8B8A8_UNORM: case VK_FORMAT_R8G8B8A8_SRGB: return DXGI_FORMAT_R8G8B8A8_UNORM;
  case VK_FORMAT_A8B8G8R8_UNORM_PACK32: case VK_FORMAT_A8B8G8R8_SRGB_PACK32: return DXGI_FORMAT_R8G8B8A8_UNORM;
  case VK_FORMAT_A2B10G10R10_UNORM_PACK32: return DXGI_FORMAT_R10G10B10A2_UNORM;
  case VK_FORMAT_R16G16B16A16_SFLOAT: return DXGI_FORMAT_R16G16B16A16_FLOAT;
  default: return DXGI_FORMAT_UNKNOWN;
  }
}

// ---------- the shared pictures ----------

// Everything of ours on the device goes, the GPU done with it first. Under the lock.
static void vk_drop() {
  Dev *d = V.d;
  if (!d) return;
  for (auto &b : V.b) {
    if (b.sent) d->WaitForFences(d->h, 1, &b.done, VK_TRUE, 2000000000ull);
    if (b.img) d->DestroyImage(d->h, b.img, 0);
    if (b.mem) d->FreeMemory(d->h, b.mem, 0);
    if (b.pool) d->DestroyCommandPool(d->h, b.pool, 0);
    if (b.done) d->DestroyFence(d->h, b.done, 0);
  }
  if (V.fence) d->DestroySemaphore(d->h, V.fence, 0);
  V = {};
}
#define VK(x) do { VkResult r_ = (x); if (r_) { S->errline = __LINE__; S->err = (LONG)(0x20000000 | (0xffffff & -r_)); return false; } } while (0)
static bool vk_make(Dev *d, Swap *s, uint32_t family) {
  V.d = d, V.family = family;
  auto mp = (PFN_vkGetPhysicalDeviceMemoryProperties)d->inst->gipa(d->inst->h, "vkGetPhysicalDeviceMemoryProperties");
  VkPhysicalDeviceMemoryProperties m;
  mp(d->phys, &m);
  VkSemaphoreCreateInfo si = {VK_STRUCTURE_TYPE_SEMAPHORE_CREATE_INFO};
  VK(d->CreateSemaphore(d->h, &si, 0, &V.fence));
  VkImportSemaphoreWin32HandleInfoKHR in = {VK_STRUCTURE_TYPE_IMPORT_SEMAPHORE_WIN32_HANDLE_INFO_KHR};
  in.semaphore = V.fence, in.handleType = VK_EXTERNAL_SEMAPHORE_HANDLE_TYPE_D3D12_FENCE_BIT, in.handle = (HANDLE)S->fence;
  VK(d->ImportSemaphoreWin32HandleKHR(d->h, &in));
  for (int i = 0; i < SLOTS; i++) {
    auto &b = V.b[i];
    const VkExternalMemoryHandleTypeFlagBits kind = VK_EXTERNAL_MEMORY_HANDLE_TYPE_D3D11_TEXTURE_BIT;
    VkExternalMemoryImageCreateInfo ei = {VK_STRUCTURE_TYPE_EXTERNAL_MEMORY_IMAGE_CREATE_INFO, 0, (VkExternalMemoryHandleTypeFlags)kind};
    VkImageCreateInfo ci = {VK_STRUCTURE_TYPE_IMAGE_CREATE_INFO, &ei};
    ci.imageType = VK_IMAGE_TYPE_2D, ci.format = s->format, ci.extent = {s->w, s->h_px, 1}, ci.mipLevels = ci.arrayLayers = 1;
    ci.samples = VK_SAMPLE_COUNT_1_BIT, ci.tiling = VK_IMAGE_TILING_OPTIMAL;
    ci.usage = VK_IMAGE_USAGE_TRANSFER_DST_BIT | VK_IMAGE_USAGE_SAMPLED_BIT | VK_IMAGE_USAGE_COLOR_ATTACHMENT_BIT;
    VK(d->CreateImage(d->h, &ci, 0, &b.img));
    VkMemoryRequirements r;
    d->GetImageMemoryRequirements(d->h, b.img, &r);
    VkMemoryWin32HandlePropertiesKHR hp = {VK_STRUCTURE_TYPE_MEMORY_WIN32_HANDLE_PROPERTIES_KHR};
    VK(d->GetMemoryWin32HandlePropertiesKHR(d->h, kind, (HANDLE)S->tex[i], &hp));
    uint32_t type = ~0u;
    for (uint32_t t = 0; t < m.memoryTypeCount && type == ~0u; t++)
      if (r.memoryTypeBits & hp.memoryTypeBits & 1u << t && m.memoryTypes[t].propertyFlags & VK_MEMORY_PROPERTY_DEVICE_LOCAL_BIT) type = t;
    VK(type == ~0u ? VK_ERROR_INVALID_EXTERNAL_HANDLE : VK_SUCCESS);
    VkMemoryDedicatedAllocateInfo di = {VK_STRUCTURE_TYPE_MEMORY_DEDICATED_ALLOCATE_INFO, 0, b.img};
    VkImportMemoryWin32HandleInfoKHR ii = {VK_STRUCTURE_TYPE_IMPORT_MEMORY_WIN32_HANDLE_INFO_KHR, &di, kind, (HANDLE)S->tex[i]};
    VkMemoryAllocateInfo ai = {VK_STRUCTURE_TYPE_MEMORY_ALLOCATE_INFO, &ii, r.size, type};
    VK(d->AllocateMemory(d->h, &ai, 0, &b.mem));
    VK(d->BindImageMemory(d->h, b.img, b.mem, 0));
    VkCommandPoolCreateInfo pi = {VK_STRUCTURE_TYPE_COMMAND_POOL_CREATE_INFO, 0, VK_COMMAND_POOL_CREATE_TRANSIENT_BIT, family};
    VK(d->CreateCommandPool(d->h, &pi, 0, &b.pool));
    VkCommandBufferAllocateInfo bi = {VK_STRUCTURE_TYPE_COMMAND_BUFFER_ALLOCATE_INFO, 0, b.pool, VK_COMMAND_BUFFER_LEVEL_PRIMARY, 1};
    VK(d->AllocateCommandBuffers(d->h, &bi, &b.cmd));
    if (d->set_loader) d->set_loader(d->h, b.cmd); else KEY(b.cmd) = d->key;
    VkFenceCreateInfo fi = {VK_STRUCTURE_TYPE_FENCE_CREATE_INFO};
    VK(d->CreateFence(d->h, &fi, 0, &b.done));
  }
  return true;
}

// The frame copied for Luch; the semaphore the present then waits for, or 0 to present as asked. Under the lock.
static VkSemaphore vk_take(Dev *d, Swap *s, VkQueue q, const VkPresentInfoKHR *pi, LONG64 t0) {
  void *me = s;
  if (me != chain && chain && t0 - chain_at < qpf / 2) return 0; // another one, while ours still shows
  if (s->w != gw || s->h_px != gh || s->dxgi != gfmt || (V.d && V.d != d)) {
    // The shared textures have the old picture's shape: Luch comes again with new ones.
    S->errline = __LINE__, S->err = CHANGED;
    return 0;
  }
  chain = (IDXGISwapChain *)me, chain_at = t0;
  if (t0 < nextt) return 0;
  uint32_t family = ~0u, image = pi->pImageIndices[0];
  for (int i = 0; i < d->n_queues; i++) if (d->queues[i].q == q) family = d->queues[i].family;
  if (family == ~0u || image >= s->n || pi->waitSemaphoreCount > 16) return 0;
  if (V.d && V.family != family) vk_drop();
  if (!V.d && !vk_make(d, s, family)) return 0;
  if (!s->present[image]) {
    VkSemaphoreCreateInfo si = {VK_STRUCTURE_TYPE_SEMAPHORE_CREATE_INFO};
    if (d->CreateSemaphore(d->h, &si, 0, &s->present[image])) return 0;
  }
  int at = 0;
  for (; at < SLOTS; at++) if (!S->busy[at] && (!V.b[at].sent || d->GetFenceStatus(d->h, V.b[at].done) == VK_SUCCESS)) break;
  if (at == SLOTS) { InterlockedIncrement64(&S->nofree); return 0; }
  auto &b = V.b[at];
  if (b.sent) { d->ResetFences(d->h, 1, &b.done); b.sent = false; }
  d->ResetCommandPool(d->h, b.pool, 0);
  VkCommandBufferBeginInfo bi = {VK_STRUCTURE_TYPE_COMMAND_BUFFER_BEGIN_INFO, 0, VK_COMMAND_BUFFER_USAGE_ONE_TIME_SUBMIT_BIT};
  if (d->BeginCommandBuffer(b.cmd, &bi)) return 0;
  const VkImageSubresourceRange all = {VK_IMAGE_ASPECT_COLOR_BIT, 0, 1, 0, 1};
  const uint32_t same = VK_QUEUE_FAMILY_IGNORED;
  VkImageMemoryBarrier in[2] = {
      {VK_STRUCTURE_TYPE_IMAGE_MEMORY_BARRIER, 0, VK_ACCESS_MEMORY_WRITE_BIT, VK_ACCESS_TRANSFER_READ_BIT, VK_IMAGE_LAYOUT_PRESENT_SRC_KHR,
       VK_IMAGE_LAYOUT_TRANSFER_SRC_OPTIMAL, same, same, s->img[image], all},
      {VK_STRUCTURE_TYPE_IMAGE_MEMORY_BARRIER, 0, 0, VK_ACCESS_TRANSFER_WRITE_BIT, VK_IMAGE_LAYOUT_UNDEFINED,
       VK_IMAGE_LAYOUT_TRANSFER_DST_OPTIMAL, same, same, b.img, all}};
  d->CmdPipelineBarrier(b.cmd, VK_PIPELINE_STAGE_ALL_COMMANDS_BIT, VK_PIPELINE_STAGE_TRANSFER_BIT, 0, 0, 0, 0, 0, 2, in);
  const VkImageSubresourceLayers one = {VK_IMAGE_ASPECT_COLOR_BIT, 0, 0, 1};
  VkImageCopy c = {one, {0, 0, 0}, one, {0, 0, 0}, {s->w, s->h_px, 1}};
  d->CmdCopyImage(b.cmd, s->img[image], VK_IMAGE_LAYOUT_TRANSFER_SRC_OPTIMAL, b.img, VK_IMAGE_LAYOUT_TRANSFER_DST_OPTIMAL, 1, &c);
  VkImageMemoryBarrier out[2] = {
      {VK_STRUCTURE_TYPE_IMAGE_MEMORY_BARRIER, 0, VK_ACCESS_TRANSFER_READ_BIT, VK_ACCESS_MEMORY_READ_BIT, VK_IMAGE_LAYOUT_TRANSFER_SRC_OPTIMAL,
       VK_IMAGE_LAYOUT_PRESENT_SRC_KHR, same, same, s->img[image], all},
      {VK_STRUCTURE_TYPE_IMAGE_MEMORY_BARRIER, 0, VK_ACCESS_TRANSFER_WRITE_BIT, 0, VK_IMAGE_LAYOUT_TRANSFER_DST_OPTIMAL,
       VK_IMAGE_LAYOUT_GENERAL, family, VK_QUEUE_FAMILY_EXTERNAL, b.img, all}};
  d->CmdPipelineBarrier(b.cmd, VK_PIPELINE_STAGE_TRANSFER_BIT, VK_PIPELINE_STAGE_ALL_COMMANDS_BIT, 0, 0, 0, 0, 0, 2, out);
  if (d->EndCommandBuffer(b.cmd)) return 0;
  VkPipelineStageFlags stages[16];
  for (auto &x : stages) x = VK_PIPELINE_STAGE_ALL_COMMANDS_BIT;
  LONG64 n = mark(at, t0);
  // Two of the fence's numbers, as DirectX's hook signals them: the game's frame drawn, ours copied.
  const UINT64 first = 2 * n - 1, second[2] = {(UINT64)(2 * n), 0};
  VkD3D12FenceSubmitInfoKHR f1 = {VK_STRUCTURE_TYPE_D3D12_FENCE_SUBMIT_INFO_KHR}, f2 = f1;
  f1.signalSemaphoreValuesCount = 1, f1.pSignalSemaphoreValues = &first;
  f2.signalSemaphoreValuesCount = 2, f2.pSignalSemaphoreValues = second;
  VkSemaphore done[2] = {V.fence, s->present[image]};
  VkSubmitInfo su[2] = {{VK_STRUCTURE_TYPE_SUBMIT_INFO, &f1, pi->waitSemaphoreCount, pi->pWaitSemaphores, stages, 0, 0, 1, done},
                        {VK_STRUCTURE_TYPE_SUBMIT_INFO, &f2, 0, 0, 0, 1, &b.cmd, 2, done}};
  VkResult r = d->QueueSubmit(q, 2, su, b.done);
  if (r) {
    S->errline = __LINE__, S->err = (LONG)(0x20000000 | (0xffffff & -r));
    return 0;
  }
  b.sent = true;
  LONG64 step = qpf / S->fps;
  nextt = nextt + step < t0 ? t0 + step / 2 : nextt + step;
  return s->present[image];
}

// At a present, while Luch is here. Under the lock.
static VkSemaphore vk_picture(Dev *d, Swap *s, VkQueue q, const VkPresentInfoKHR *pi) {
  InterlockedIncrement64(&S->presents);
  if (!d->able || !s->readable || s->w < 320) return 0;
  LONG64 t = qpc();
  if (S->state == STARTED) {
    auto props = (PFN_vkGetPhysicalDeviceProperties2)d->inst->gipa(d->inst->h, "vkGetPhysicalDeviceProperties2");
    if (!props) props = (PFN_vkGetPhysicalDeviceProperties2)d->inst->gipa(d->inst->h, "vkGetPhysicalDeviceProperties2KHR");
    if (!props) return 0;
    VkPhysicalDeviceIDProperties id = {VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_ID_PROPERTIES};
    VkPhysicalDeviceProperties2 p = {VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_PROPERTIES_2, &id};
    props(d->phys, &p);
    if (!id.deviceLUIDValid) return 0;
    memcpy(&S->luid, id.deviceLUID, sizeof S->luid);
    S->w = gw = s->w, S->h = gh = s->h_px, S->fmt = gfmt = s->dxgi, S->api = 1;
    S->screen_hdr = s->pq; // here the swap chain itself says what its 10 bits are
    InterlockedIncrement(&S->changed);
    InterlockedCompareExchange(&S->state, DESCRIBED, STARTED);
    return 0;
  }
  if (S->state != READY || !S->on || S->err || S->api != 1) return 0;
  VkSemaphore r = vk_take(d, s, q, pi, t);
  t = qpc() - t;
  S->ticks += t;
  if (t > S->maxticks) S->maxticks = t;
  return r;
}

// ---------- the calls on the way ----------

static VKAPI_ATTR VkResult VKAPI_CALL QueuePresentKHR(VkQueue q, const VkPresentInfoKHR *pi) {
  VkSemaphore wait = 0;
  Dev *d;
  {
    Locked l;
    d = dev_of(KEY(q));
    if (running && pi->swapchainCount == 1)
      for (Swap *s = d->swaps; s; s = s->next) if (s->h == pi->pSwapchains[0]) { wait = vk_picture(d, s, q, pi); break; }
  }
  VkPresentInfoKHR p = *pi;
  if (wait) p.waitSemaphoreCount = 1, p.pWaitSemaphores = &wait;
  return d->QueuePresentKHR(q, &p);
}
static VKAPI_ATTR VkResult VKAPI_CALL CreateSwapchainKHR(VkDevice dev, const VkSwapchainCreateInfoKHR *ci, const VkAllocationCallbacks *a, VkSwapchainKHR *out) {
  Dev *d = dev_locked(KEY(dev));
  VkSwapchainCreateInfoKHR c = *ci;
  bool linear = ci->imageColorSpace == VK_COLOR_SPACE_EXTENDED_SRGB_LINEAR_EXT, pq = ci->imageColorSpace == VK_COLOR_SPACE_HDR10_ST2084_EXT;
  DXGI_FORMAT f = dxgi_of(ci->imageFormat);
  bool plain = f && ci->imageArrayLayers == 1 && (f == DXGI_FORMAT_R16G16B16A16_FLOAT) == linear &&
               (linear || ci->imageColorSpace == VK_COLOR_SPACE_SRGB_NONLINEAR_KHR || (pq && f == DXGI_FORMAT_R10G10B10A2_UNORM));
  if (d->able && plain) c.imageUsage |= VK_IMAGE_USAGE_TRANSFER_SRC_BIT;
  VkResult r = d->CreateSwapchainKHR(dev, &c, a, out);
  if (r != VK_SUCCESS && c.imageUsage != ci->imageUsage) { plain = false; r = d->CreateSwapchainKHR(dev, ci, a, out); }
  if (r != VK_SUCCESS || !d->able) return r;
  auto s = (Swap *)calloc(1, sizeof(Swap));
  if (!s) return r;
  s->h = *out, s->format = ci->imageFormat, s->dxgi = f, s->pq = pq, s->w = ci->imageExtent.width, s->h_px = ci->imageExtent.height, s->n = MAX_IMAGES;
  s->readable = plain && d->GetSwapchainImagesKHR(dev, *out, &s->n, s->img) == VK_SUCCESS;
  Locked l;
  s->next = d->swaps, d->swaps = s;
  return r;
}
// Under the lock; the game says the swap chain is not in use.
static void vk_forget(Dev *d, Swap *s) {
  if (V.d == d) for (auto &b : V.b) if (b.sent) d->WaitForFences(d->h, 1, &b.done, VK_TRUE, 2000000000ull);
  for (auto x : s->present) if (x) d->DestroySemaphore(d->h, x, 0);
  if (chain == (IDXGISwapChain *)s) chain = 0;
  free(s);
}
static VKAPI_ATTR void VKAPI_CALL DestroySwapchainKHR(VkDevice dev, VkSwapchainKHR h, const VkAllocationCallbacks *a) {
  Dev *d;
  {
    Locked l;
    d = dev_of(KEY(dev));
    for (Swap **p = &d->swaps; *p; p = &(*p)->next) if ((*p)->h == h && h) { Swap *s = *p; *p = s->next; vk_forget(d, s); break; }
  }
  d->DestroySwapchainKHR(dev, h, a);
}
static void keep_queue(Dev *d, VkQueue q, uint32_t family) {
  Locked l;
  bool seen = !q;
  for (int i = 0; i < d->n_queues; i++) seen |= d->queues[i].q == q;
  if (!seen && d->n_queues < 32) d->queues[d->n_queues++] = {q, family};
}
static VKAPI_ATTR void VKAPI_CALL GetDeviceQueue(VkDevice dev, uint32_t f, uint32_t i, VkQueue *q) {
  Dev *d = dev_locked(KEY(dev));
  d->GetDeviceQueue(dev, f, i, q);
  keep_queue(d, *q, f);
}
static VKAPI_ATTR void VKAPI_CALL GetDeviceQueue2(VkDevice dev, const VkDeviceQueueInfo2 *i, VkQueue *q) {
  Dev *d = dev_locked(KEY(dev));
  d->GetDeviceQueue2(dev, i, q);
  keep_queue(d, *q, i->queueFamilyIndex);
}
static VKAPI_ATTR void VKAPI_CALL DestroyDevice(VkDevice dev, const VkAllocationCallbacks *a) {
  if (!dev) return;
  Dev *d = 0;
  {
    Locked l;
    for (Dev **p = &devs; *p; p = &(*p)->next) if ((*p)->key == KEY(dev)) { d = *p; *p = d->next; break; }
    if (d) while (d->swaps) { Swap *s = d->swaps; d->swaps = s->next; vk_forget(d, s); }
    if (d && V.d == d) vk_drop();
  }
  if (d) { d->DestroyDevice(dev, a); free(d); }
}

template <class T> static T *link(const void *next, VkStructureType type, VkLayerFunction f) {
  auto l = (T *)next;
  while (l && !(l->sType == type && l->function == f)) l = (T *)l->pNext;
  return l;
}
static VKAPI_ATTR VkResult VKAPI_CALL CreateInstance(const VkInstanceCreateInfo *ci, const VkAllocationCallbacks *a, VkInstance *out) {
  auto l = link<VkLayerInstanceCreateInfo>(ci->pNext, VK_STRUCTURE_TYPE_LOADER_INSTANCE_CREATE_INFO, VK_LAYER_LINK_INFO);
  if (!l) return VK_ERROR_INITIALIZATION_FAILED;
  auto gipa = l->u.pLayerInfo->pfnNextGetInstanceProcAddr;
  l->u.pLayerInfo = l->u.pLayerInfo->pNext;
  VkResult r = ((PFN_vkCreateInstance)gipa(0, "vkCreateInstance"))(ci, a, out);
  if (r != VK_SUCCESS) return r;
  auto i = (Inst *)calloc(1, sizeof(Inst));
  if (!i) return r;
  i->key = KEY(*out), i->h = *out, i->gipa = gipa;
  Locked k;
  i->next = insts, insts = i;
  return r;
}
static VKAPI_ATTR void VKAPI_CALL DestroyInstance(VkInstance h, const VkAllocationCallbacks *a) {
  if (!h) return;
  Inst *i = 0;
  {
    Locked l;
    for (Inst **p = &insts; *p; p = &(*p)->next) if ((*p)->key == KEY(h)) { i = *p; *p = i->next; break; }
  }
  if (i) { ((PFN_vkDestroyInstance)i->gipa(h, "vkDestroyInstance"))(h, a); free(i); }
}
static VKAPI_ATTR VkResult VKAPI_CALL CreateDevice(VkPhysicalDevice phys, const VkDeviceCreateInfo *ci, const VkAllocationCallbacks *a, VkDevice *out) {
  Inst *inst;
  { Locked k; inst = inst_of(KEY(phys)); }
  auto l = link<VkLayerDeviceCreateInfo>(ci->pNext, VK_STRUCTURE_TYPE_LOADER_DEVICE_CREATE_INFO, VK_LAYER_LINK_INFO);
  auto ld = link<VkLayerDeviceCreateInfo>(ci->pNext, VK_STRUCTURE_TYPE_LOADER_DEVICE_CREATE_INFO, VK_LOADER_DATA_CALLBACK);
  if (!inst || !l) return VK_ERROR_INITIALIZATION_FAILED;
  auto gipa = l->u.pLayerInfo->pfnNextGetInstanceProcAddr;
  auto gdpa = l->u.pLayerInfo->pfnNextGetDeviceProcAddr;
  auto create = (PFN_vkCreateDevice)gipa(inst->h, "vkCreateDevice");
  VkLayerDeviceLink *next = l->u.pLayerInfo;
  l->u.pLayerInfo = next->pNext;
  // What sharing a frame needs, added to what the game asked for where the driver has it all.
  static const char *const need[] = {"VK_KHR_external_memory", "VK_KHR_external_memory_win32", "VK_KHR_external_semaphore",
                                     "VK_KHR_external_semaphore_win32", "VK_KHR_get_memory_requirements2", "VK_KHR_dedicated_allocation"};
  const uint32_t n_need = sizeof need / sizeof *need;
  auto en = (PFN_vkEnumerateDeviceExtensionProperties)inst->gipa(inst->h, "vkEnumerateDeviceExtensionProperties");
  uint32_t n = 0, have = 0;
  VkExtensionProperties *ex = 0;
  if (en && en(phys, 0, &n, 0) == VK_SUCCESS && (ex = (VkExtensionProperties *)calloc(n + 1, sizeof *ex))) en(phys, 0, &n, ex);
  for (auto name : need) for (uint32_t k = 0; ex && k < n; k++) if (!strcmp(name, ex[k].extensionName)) { have++; break; }
  free(ex);
  bool able = have == n_need;
  VkDeviceCreateInfo c = *ci;
  auto names = (const char **)calloc(ci->enabledExtensionCount + n_need, sizeof(char *));
  if (!names) able = false;
  uint32_t m = 0;
  for (; able && m < ci->enabledExtensionCount; m++) names[m] = ci->ppEnabledExtensionNames[m];
  for (uint32_t i = 0; able && i < n_need; i++) {
    bool there = false;
    for (uint32_t k = 0; k < m; k++) there |= !strcmp(names[k], need[i]);
    if (!there) names[m++] = need[i];
  }
  if (able) c.enabledExtensionCount = m, c.ppEnabledExtensionNames = names;
  VkResult r = create(phys, &c, a, out);
  if (r != VK_SUCCESS && able) { able = false; l->u.pLayerInfo = next->pNext; r = create(phys, ci, a, out); }
  free(names);
  if (r != VK_SUCCESS) return r;
  auto d = (Dev *)calloc(1, sizeof(Dev));
  if (!d) return VK_ERROR_OUT_OF_HOST_MEMORY;
  d->key = KEY(*out), d->h = *out, d->phys = phys, d->inst = inst, d->gdpa = gdpa, d->set_loader = ld ? ld->u.pfnSetDeviceLoaderData : 0;
#define X(f) d->f = (PFN_vk##f)gdpa(*out, "vk" #f);
  DEV_FNS(X)
#undef X
  d->able = able && d->GetMemoryWin32HandlePropertiesKHR && d->ImportSemaphoreWin32HandleKHR && d->QueuePresentKHR;
  Locked k;
  d->next = devs, devs = d;
  return r;
}

static VKAPI_ATTR PFN_vkVoidFunction VKAPI_CALL get_device_proc(VkDevice dev, const char *name);
static VKAPI_ATTR PFN_vkVoidFunction VKAPI_CALL get_instance_proc(VkInstance h, const char *name);
static PFN_vkVoidFunction vk_ours(const char *name, bool device_only) {
#define F(n) if (!strcmp(name, "vk" #n)) return (PFN_vkVoidFunction)n;
  F(DestroyDevice) F(GetDeviceQueue) F(GetDeviceQueue2) F(CreateSwapchainKHR) F(DestroySwapchainKHR) F(QueuePresentKHR)
  if (!strcmp(name, "vkGetDeviceProcAddr")) return (PFN_vkVoidFunction)get_device_proc;
  if (device_only) return 0;
  F(CreateInstance) F(DestroyInstance) F(CreateDevice)
#undef F
  if (!strcmp(name, "vkGetInstanceProcAddr")) return (PFN_vkVoidFunction)get_instance_proc;
  return 0;
}
static VKAPI_ATTR PFN_vkVoidFunction VKAPI_CALL get_device_proc(VkDevice dev, const char *name) {
  Dev *d = dev_locked(KEY(dev));
  PFN_vkVoidFunction next = d ? d->gdpa(dev, name) : 0, f = vk_ours(name, true);
  return f && next ? f : next; // an extension the game did not turn on stays unknown to it
}
static VKAPI_ATTR PFN_vkVoidFunction VKAPI_CALL get_instance_proc(VkInstance h, const char *name) {
  PFN_vkVoidFunction f = vk_ours(name, false);
  if (f) return f;
  if (!h) return 0;
  Locked l;
  Inst *i = inst_of(KEY(h));
  return i ? i->gipa(h, name) : 0;
}
extern "C" __declspec(dllexport) VKAPI_ATTR VkResult VKAPI_CALL vkNegotiateLoaderLayerInterfaceVersion(VkNegotiateLayerInterface *v) {
  if (v->loaderLayerInterfaceVersion < 2) return VK_ERROR_INITIALIZATION_FAILED;
  v->loaderLayerInterfaceVersion = 2;
  v->pfnGetInstanceProcAddr = get_instance_proc, v->pfnGetDeviceProcAddr = get_device_proc, v->pfnGetPhysicalDeviceProcAddr = 0;
  return VK_SUCCESS;
}

// Whether the game draws with Vulkan: the driver may present through DirectX underneath, which is not looked at then.
static bool vk_here() {
  Locked l;
  for (Dev *d = devs; d; d = d->next) if (d->swaps) return true;
  return false;
}
