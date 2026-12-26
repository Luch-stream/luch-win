// The DLL in the game. At Present the game's finished picture is copied and drawn as NV12 (or P010) into a texture
// shared with Luch, on the game's own queue: it follows the frame at once, waits for nothing and needs no rights.
// Never blocks the game: no free texture, no picture. Any failure ends the taking (Shared::err) and Luch goes back to
// capturing the screen. When Luch says STOP, or its process ends, the methods' tables are put back; the DLL stays
// loaded, for another program may have hooked after it and call through.
#define WIDL_EXPLICIT_AGGREGATE_RETURNS
#include <initguid.h>
#include "section.h"
#include <d3d11_4.h>
#include <d3d12.h>
#include <dxgi1_4.h>

static_assert(sizeof(Shared) == SECTION, "section.h: SECTION");
static Shared *S;
static volatile LONG inside, running;
static LONG64 qpf;

static LONG64 qpc() { LARGE_INTEGER t; QueryPerformanceCounter(&t); return t.QuadPart; }
static bool bad(HRESULT h, int line) {
  if (SUCCEEDED(h)) return false;
  S->errline = line;
  S->err = h;
  return true;
}
#define TRY(x) if (bad((x), __LINE__)) return false
template <class T> static void let(T *&p) { if (p) p->Release(); p = 0; }

typedef HRESULT(WINAPI *PresentF)(IDXGISwapChain *, UINT, UINT);
typedef HRESULT(WINAPI *Present1F)(IDXGISwapChain1 *, UINT, UINT, const DXGI_PRESENT_PARAMETERS *);
typedef void(WINAPI *ExecF)(ID3D12CommandQueue *, UINT, ID3D12CommandList *const *);
static PresentF oPresent;
static Present1F oPresent1;
static ExecF oExec;
static void **vChain, **vQueue;
static ID3D12CommandQueue *volatile queue;

// The swap chain pictures are taken from (compared only, never called later), and its pictures' shape.
static IDXGISwapChain *chain;
static LONG64 chain_at;
static UINT gw, gh, gsamples;
static DXGI_FORMAT gfmt;
static LONG64 number, nextt, used[SLOTS];

struct Constants {
  float cur[4];
  UINT cursize[2], from, ten;
  float white, pad[3], step[2], pad2[2];
};
static LONG cursor_had;

static DXGI_FORMAT plain(DXGI_FORMAT f) {
  switch (f) {
  case DXGI_FORMAT_R8G8B8A8_UNORM_SRGB: case DXGI_FORMAT_R8G8B8A8_TYPELESS: return DXGI_FORMAT_R8G8B8A8_UNORM;
  case DXGI_FORMAT_B8G8R8A8_UNORM_SRGB: case DXGI_FORMAT_B8G8R8A8_TYPELESS: return DXGI_FORMAT_B8G8R8A8_UNORM;
  default: return f;
  }
}
static DXGI_FORMAT typeless(DXGI_FORMAT f) {
  f = plain(f);
  return f == DXGI_FORMAT_R8G8B8A8_UNORM ? DXGI_FORMAT_R8G8B8A8_TYPELESS
       : f == DXGI_FORMAT_B8G8R8A8_UNORM ? DXGI_FORMAT_B8G8R8A8_TYPELESS : f;
}
static bool known(DXGI_FORMAT f) {
  f = plain(f);
  return f == DXGI_FORMAT_R8G8B8A8_UNORM || f == DXGI_FORMAT_B8G8R8A8_UNORM || f == DXGI_FORMAT_R10G10B10A2_UNORM ||
         f == DXGI_FORMAT_R16G16B16A16_FLOAT;
}

// Where the picture goes in the stream's frame, its aspect kept; whole pairs of pixels, for the chroma.
static void fit(UINT &x, UINT &y, UINT &w, UINT &h) {
  w = S->outw, h = S->outh;
  if ((UINT64)gw * h > (UINT64)gh * w) h = (UINT)((UINT64)w * gh / gw); else w = (UINT)((UINT64)h * gw / gh);
  // A pixel or two of difference (3440x1440 into 2580x1080 ...) is not a bar.
  if (S->outw - w < 4) w = S->outw;
  if (S->outh - h < 4) h = S->outh;
  w &= ~1u, h &= ~1u;
  x = (S->outw - w) / 2 & ~1u, y = (S->outh - h) / 2 & ~1u;
}
static Constants constants(UINT w, UINT h) {
  Constants c = {};
  DXGI_FORMAT f = plain(gfmt);
  c.from = f == DXGI_FORMAT_R16G16B16A16_FLOAT ? 2 : f == DXGI_FORMAT_R10G10B10A2_UNORM && S->screen_hdr ? 1 : 0;
  c.ten = S->ten;
  c.white = S->white;
  if (S->cursor_on && S->cursor_w && S->cursor_w <= CURSOR && S->cursor_h <= CURSOR) {
    for (int i = 0; i < 4; i++) c.cur[i] = S->cursor[i];
    c.cursize[0] = S->cursor_w, c.cursize[1] = S->cursor_h;
  }
  c.step[0] = .5f / w, c.step[1] = .5f / h; // a chroma sample is two pixels wide: a quarter of it
  return c;
}
static int free_slot(LONG64 done) {
  for (int i = 0; i < SLOTS; i++) if (!S->busy[i] && used[i] <= done) return i;
  InterlockedIncrement64(&S->nofree);
  return -1;
}

// Slot `s` is the next picture's, said before the GPU gets it: Luch waits for its fence and never misses a quick one.
static LONG64 mark(int s, LONG64 t0) {
  LONG64 n = ++number;
  used[s] = 2 * n;
  S->slot[s] = {t0, n};
  InterlockedIncrement64(&S->taken);
  InterlockedExchange(&S->busy[s], 1);
  return n;
}

// ---------- DirectX 12 ----------

static struct {
  ID3D12Device *d;
  ID3D12Resource *copy, *cursor, *tex[SLOTS];
  void *cursor_at;
  ID3D12Fence *f;
  ID3D12CommandAllocator *al[SLOTS];
  ID3D12GraphicsCommandList *l;
  ID3D12RootSignature *rs;
  ID3D12PipelineState *ps[2];
  ID3D12DescriptorHeap *srv, *rtv;
  UINT step;
} T;

static void drop12() {
  for (int i = 0; i < SLOTS; i++) { let(T.tex[i]); let(T.al[i]); }
  let(T.copy); let(T.cursor); let(T.f); let(T.l); let(T.rs); let(T.ps[0]); let(T.ps[1]); let(T.srv); let(T.rtv); let(T.d);
  T = {};
}
// The copy of the back buffer, for its size and format.
static bool copy12() {
  let(T.copy);
  D3D12_HEAP_PROPERTIES hp = {D3D12_HEAP_TYPE_DEFAULT};
  D3D12_RESOURCE_DESC d = {};
  d.Dimension = D3D12_RESOURCE_DIMENSION_TEXTURE2D;
  d.Width = gw, d.Height = gh, d.DepthOrArraySize = d.MipLevels = 1, d.Format = typeless(gfmt), d.SampleDesc.Count = 1;
  TRY(T.d->CreateCommittedResource(&hp, D3D12_HEAP_FLAG_NONE, &d, D3D12_RESOURCE_STATE_COPY_DEST, 0, __uuidof(ID3D12Resource), (void **)&T.copy));
  D3D12_CPU_DESCRIPTOR_HANDLE at;
  T.srv->GetCPUDescriptorHandleForHeapStart(&at);
  D3D12_SHADER_RESOURCE_VIEW_DESC sd = {plain(gfmt), D3D12_SRV_DIMENSION_TEXTURE2D, D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING};
  sd.Texture2D.MipLevels = 1;
  T.d->CreateShaderResourceView(T.copy, &sd, at);
  return true;
}
static bool make12(ID3D12Device *d) {
  T.d = d;
  d->AddRef();
  TRY(d->OpenSharedHandle((HANDLE)S->fence, __uuidof(ID3D12Fence), (void **)&T.f));
  D3D12_DESCRIPTOR_HEAP_DESC h = {D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV, 1, D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE};
  TRY(d->CreateDescriptorHeap(&h, __uuidof(ID3D12DescriptorHeap), (void **)&T.srv));
  h = {D3D12_DESCRIPTOR_HEAP_TYPE_RTV, 2 * SLOTS};
  TRY(d->CreateDescriptorHeap(&h, __uuidof(ID3D12DescriptorHeap), (void **)&T.rtv));
  T.step = d->GetDescriptorHandleIncrementSize(D3D12_DESCRIPTOR_HEAP_TYPE_RTV);
  DXGI_FORMAT planes[2] = {S->ten ? DXGI_FORMAT_R16_UNORM : DXGI_FORMAT_R8_UNORM, S->ten ? DXGI_FORMAT_R16G16_UNORM : DXGI_FORMAT_R8G8_UNORM};
  D3D12_CPU_DESCRIPTOR_HANDLE c0;
  T.rtv->GetCPUDescriptorHandleForHeapStart(&c0);
  for (int i = 0; i < SLOTS; i++) {
    TRY(d->OpenSharedHandle((HANDLE)S->tex[i], __uuidof(ID3D12Resource), (void **)&T.tex[i]));
    for (int p = 0; p < 2; p++) {
      D3D12_RENDER_TARGET_VIEW_DESC r = {planes[p], D3D12_RTV_DIMENSION_TEXTURE2D};
      r.Texture2D.PlaneSlice = p;
      D3D12_CPU_DESCRIPTOR_HANDLE a = {c0.ptr + (SIZE_T)(2 * i + p) * T.step};
      d->CreateRenderTargetView(T.tex[i], &r, a);
    }
    TRY(d->CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT, __uuidof(ID3D12CommandAllocator), (void **)&T.al[i]));
  }
  D3D12_HEAP_PROPERTIES up = {D3D12_HEAP_TYPE_UPLOAD};
  D3D12_RESOURCE_DESC bd = {};
  bd.Dimension = D3D12_RESOURCE_DIMENSION_BUFFER;
  bd.Width = sizeof S->pixels, bd.Height = bd.DepthOrArraySize = bd.MipLevels = 1, bd.SampleDesc.Count = 1, bd.Layout = D3D12_TEXTURE_LAYOUT_ROW_MAJOR;
  TRY(d->CreateCommittedResource(&up, D3D12_HEAP_FLAG_NONE, &bd, D3D12_RESOURCE_STATE_GENERIC_READ, 0, __uuidof(ID3D12Resource), (void **)&T.cursor));
  TRY(T.cursor->Map(0, 0, &T.cursor_at));
  D3D12_DESCRIPTOR_RANGE rg = {D3D12_DESCRIPTOR_RANGE_TYPE_SRV, 1, 0, 0, 0};
  D3D12_ROOT_PARAMETER rp[3] = {};
  rp[0].ParameterType = D3D12_ROOT_PARAMETER_TYPE_DESCRIPTOR_TABLE;
  rp[0].DescriptorTable = {1, &rg};
  rp[1].ParameterType = D3D12_ROOT_PARAMETER_TYPE_32BIT_CONSTANTS;
  rp[1].Constants = {0, 0, sizeof(Constants) / 4};
  rp[2].ParameterType = D3D12_ROOT_PARAMETER_TYPE_SRV;
  rp[2].Descriptor = {1, 0};
  for (auto &x : rp) x.ShaderVisibility = D3D12_SHADER_VISIBILITY_PIXEL;
  D3D12_STATIC_SAMPLER_DESC ss = {};
  ss.Filter = D3D12_FILTER_MIN_MAG_LINEAR_MIP_POINT;
  ss.AddressU = ss.AddressV = ss.AddressW = D3D12_TEXTURE_ADDRESS_MODE_CLAMP;
  ss.MaxLOD = 1, ss.ShaderVisibility = D3D12_SHADER_VISIBILITY_PIXEL;
  D3D12_ROOT_SIGNATURE_DESC rd = {3, rp, 1, &ss, D3D12_ROOT_SIGNATURE_FLAG_NONE};
  ID3DBlob *sb = 0, *eb = 0;
  auto ser = (HRESULT(WINAPI *)(const D3D12_ROOT_SIGNATURE_DESC *, D3D_ROOT_SIGNATURE_VERSION, ID3DBlob **, ID3DBlob **))GetProcAddress(GetModuleHandleA("d3d12.dll"), "D3D12SerializeRootSignature");
  TRY(ser ? ser(&rd, D3D_ROOT_SIGNATURE_VERSION_1, &sb, &eb) : E_NOINTERFACE);
  HRESULT made = d->CreateRootSignature(0, sb->GetBufferPointer(), sb->GetBufferSize(), __uuidof(ID3D12RootSignature), (void **)&T.rs);
  let(sb); let(eb);
  TRY(made);
  D3D12_GRAPHICS_PIPELINE_STATE_DESC p = {};
  p.pRootSignature = T.rs;
  p.VS = {S->code, S->vs};
  p.BlendState.RenderTarget[0].RenderTargetWriteMask = 15;
  p.SampleMask = ~0u;
  p.RasterizerState.FillMode = D3D12_FILL_MODE_SOLID, p.RasterizerState.CullMode = D3D12_CULL_MODE_NONE;
  p.PrimitiveTopologyType = D3D12_PRIMITIVE_TOPOLOGY_TYPE_TRIANGLE;
  p.NumRenderTargets = 1, p.SampleDesc.Count = 1;
  for (int i = 0; i < 2; i++) {
    p.PS = {S->code + S->vs + (i ? S->y : 0), i ? S->uv : S->y};
    p.RTVFormats[0] = planes[i];
    TRY(d->CreateGraphicsPipelineState(&p, __uuidof(ID3D12PipelineState), (void **)&T.ps[i]));
  }
  TRY(d->CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, T.al[0], 0, __uuidof(ID3D12GraphicsCommandList), (void **)&T.l));
  T.l->Close();
  cursor_had = 0;
  return true;
}
static void barrier(ID3D12Resource *r, D3D12_RESOURCE_STATES a, D3D12_RESOURCE_STATES b) {
  D3D12_RESOURCE_BARRIER x = {};
  x.Type = D3D12_RESOURCE_BARRIER_TYPE_TRANSITION;
  x.Transition = {r, D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES, a, b};
  T.l->ResourceBarrier(1, &x);
}
static bool take12(IDXGISwapChain *c, LONG64 t0) {
  ID3D12CommandQueue *q = queue;
  if (!q) return false;
  int s = free_slot(T.f->GetCompletedValue());
  if (s < 0) return false;
  IDXGISwapChain3 *c3;
  TRY(c->QueryInterface(__uuidof(IDXGISwapChain3), (void **)&c3));
  UINT i = c3->GetCurrentBackBufferIndex();
  c3->Release();
  ID3D12Resource *b;
  TRY(c->GetBuffer(i, __uuidof(ID3D12Resource), (void **)&b));
  if (cursor_had != S->cursor_seq) { cursor_had = S->cursor_seq; memcpy(T.cursor_at, S->pixels, sizeof S->pixels); }
  T.al[s]->Reset();
  T.l->Reset(T.al[s], 0);
  barrier(b, D3D12_RESOURCE_STATE_PRESENT, D3D12_RESOURCE_STATE_COPY_SOURCE);
  T.l->CopyResource(T.copy, b);
  barrier(b, D3D12_RESOURCE_STATE_COPY_SOURCE, D3D12_RESOURCE_STATE_PRESENT);
  barrier(T.copy, D3D12_RESOURCE_STATE_COPY_DEST, D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE);
  barrier(T.tex[s], D3D12_RESOURCE_STATE_COMMON, D3D12_RESOURCE_STATE_RENDER_TARGET);
  UINT x, y, w, h;
  fit(x, y, w, h);
  Constants k = constants(w, h);
  T.l->SetGraphicsRootSignature(T.rs);
  T.l->SetDescriptorHeaps(1, &T.srv);
  D3D12_GPU_DESCRIPTOR_HANDLE gh_;
  T.srv->GetGPUDescriptorHandleForHeapStart(&gh_);
  T.l->SetGraphicsRootDescriptorTable(0, gh_);
  T.l->SetGraphicsRoot32BitConstants(1, sizeof k / 4, &k, 0);
  T.l->SetGraphicsRootShaderResourceView(2, T.cursor->GetGPUVirtualAddress());
  T.l->IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
  D3D12_CPU_DESCRIPTOR_HANDLE c0;
  T.rtv->GetCPUDescriptorHandleForHeapStart(&c0);
  for (int p = 0; p < 2; p++) {
    D3D12_VIEWPORT v = {(float)(x >> p), (float)(y >> p), (float)(w >> p), (float)(h >> p), 0, 1};
    D3D12_RECT r = {(LONG)(x >> p), (LONG)(y >> p), (LONG)((x + w) >> p), (LONG)((y + h) >> p)};
    D3D12_CPU_DESCRIPTOR_HANDLE a = {c0.ptr + (SIZE_T)(2 * s + p) * T.step};
    if (w != S->outw || h != S->outh) {
      float black = S->ten ? 64 * 64 / 65535.f : 16 / 255.f, grey = S->ten ? 512 * 64 / 65535.f : 128 / 255.f;
      float col[4] = {p ? grey : black, grey, 0, 0};
      T.l->ClearRenderTargetView(a, col, 0, 0);
    }
    T.l->RSSetViewports(1, &v);
    T.l->RSSetScissorRects(1, &r);
    T.l->OMSetRenderTargets(1, &a, FALSE, 0);
    T.l->SetPipelineState(T.ps[p]);
    T.l->DrawInstanced(3, 1, 0, 0);
  }
  barrier(T.tex[s], D3D12_RESOURCE_STATE_RENDER_TARGET, D3D12_RESOURCE_STATE_COMMON);
  barrier(T.copy, D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE, D3D12_RESOURCE_STATE_COPY_DEST);
  HRESULT closed = T.l->Close();
  b->Release();
  TRY(closed);
  LONG64 n = mark(s, t0);
  q->Signal(T.f, 2 * n - 1);
  ID3D12CommandList *ls = T.l;
  oExec(q, 1, &ls);
  q->Signal(T.f, 2 * n);
  return true;
}

// ---------- DirectX 11 ----------

static struct {
  ID3D11Device *d;
  ID3D11DeviceContext1 *x;
  ID3D11DeviceContext4 *x4;
  ID3DDeviceContextState *state;
  ID3D11Fence *f;
  ID3D11Texture2D *copy, *tex[SLOTS];
  ID3D11ShaderResourceView *srv, *cursrv;
  ID3D11RenderTargetView *rtv[SLOTS][2];
  ID3D11Buffer *cb, *cursor;
  ID3D11VertexShader *vs;
  ID3D11PixelShader *ps[2];
  ID3D11SamplerState *sm;
  ID3D11RasterizerState *ra;
} E;

static void drop11() {
  for (int i = 0; i < SLOTS; i++) { let(E.tex[i]); let(E.rtv[i][0]); let(E.rtv[i][1]); }
  let(E.copy); let(E.srv); let(E.cursrv); let(E.cb); let(E.cursor); let(E.vs); let(E.ps[0]); let(E.ps[1]); let(E.sm); let(E.ra);
  let(E.f); let(E.state); let(E.x4); let(E.x); let(E.d);
  E = {};
}
static bool copy11() {
  let(E.srv); let(E.copy);
  D3D11_TEXTURE2D_DESC d = {gw, gh, 1, 1, typeless(gfmt), {1, 0}, D3D11_USAGE_DEFAULT, D3D11_BIND_SHADER_RESOURCE};
  TRY(E.d->CreateTexture2D(&d, 0, &E.copy));
  D3D11_SHADER_RESOURCE_VIEW_DESC v = {plain(gfmt), D3D11_SRV_DIMENSION_TEXTURE2D};
  v.Texture2D.MipLevels = 1;
  TRY(E.d->CreateShaderResourceView(E.copy, &v, &E.srv));
  return true;
}
static bool make11(ID3D11Device *d) {
  E.d = d;
  d->AddRef();
  ID3D11Device5 *d5;
  TRY(d->QueryInterface(__uuidof(ID3D11Device5), (void **)&d5));
  HRESULT h = d5->OpenSharedFence((HANDLE)S->fence, __uuidof(ID3D11Fence), (void **)&E.f);
  D3D_FEATURE_LEVEL level = d->GetFeatureLevel(), got;
  if (SUCCEEDED(h)) h = d5->CreateDeviceContextState(d->GetCreationFlags() & D3D11_CREATE_DEVICE_SINGLETHREADED ? D3D11_1_CREATE_DEVICE_CONTEXT_STATE_SINGLETHREADED : 0, &level, 1, D3D11_SDK_VERSION, __uuidof(ID3D11Device1), &got, &E.state);
  for (int i = 0; i < SLOTS && SUCCEEDED(h); i++) h = d5->OpenSharedResource1((HANDLE)S->tex[i], __uuidof(ID3D11Texture2D), (void **)&E.tex[i]);
  d5->Release();
  TRY(h);
  ID3D11DeviceContext *x;
  d->GetImmediateContext(&x);
  h = x->QueryInterface(__uuidof(ID3D11DeviceContext1), (void **)&E.x);
  if (SUCCEEDED(h)) h = x->QueryInterface(__uuidof(ID3D11DeviceContext4), (void **)&E.x4);
  x->Release();
  TRY(h);
  DXGI_FORMAT planes[2] = {S->ten ? DXGI_FORMAT_R16_UNORM : DXGI_FORMAT_R8_UNORM, S->ten ? DXGI_FORMAT_R16G16_UNORM : DXGI_FORMAT_R8G8_UNORM};
  for (int i = 0; i < SLOTS; i++) for (int p = 0; p < 2; p++) {
    D3D11_RENDER_TARGET_VIEW_DESC r = {planes[p], D3D11_RTV_DIMENSION_TEXTURE2D};
    TRY(d->CreateRenderTargetView(E.tex[i], &r, &E.rtv[i][p]));
  }
  TRY(d->CreateVertexShader(S->code, S->vs, 0, &E.vs));
  TRY(d->CreatePixelShader(S->code + S->vs, S->y, 0, &E.ps[0]));
  TRY(d->CreatePixelShader(S->code + S->vs + S->y, S->uv, 0, &E.ps[1]));
  D3D11_BUFFER_DESC b = {sizeof(Constants), D3D11_USAGE_DEFAULT, D3D11_BIND_CONSTANT_BUFFER};
  TRY(d->CreateBuffer(&b, 0, &E.cb));
  b = {sizeof S->pixels, D3D11_USAGE_DEFAULT, D3D11_BIND_SHADER_RESOURCE, 0, D3D11_RESOURCE_MISC_BUFFER_STRUCTURED, 4};
  TRY(d->CreateBuffer(&b, 0, &E.cursor));
  TRY(d->CreateShaderResourceView(E.cursor, 0, &E.cursrv));
  D3D11_SAMPLER_DESC s = {D3D11_FILTER_MIN_MAG_LINEAR_MIP_POINT, D3D11_TEXTURE_ADDRESS_CLAMP, D3D11_TEXTURE_ADDRESS_CLAMP, D3D11_TEXTURE_ADDRESS_CLAMP};
  s.ComparisonFunc = D3D11_COMPARISON_NEVER, s.MaxLOD = 1;
  TRY(d->CreateSamplerState(&s, &E.sm));
  D3D11_RASTERIZER_DESC r = {D3D11_FILL_SOLID, D3D11_CULL_NONE};
  TRY(d->CreateRasterizerState(&r, &E.ra));
  cursor_had = 0;
  return true;
}
static bool take11(IDXGISwapChain *c, LONG64 t0) {
  int s = free_slot(E.f->GetCompletedValue());
  if (s < 0) return false;
  ID3D11Texture2D *b;
  TRY(c->GetBuffer(0, __uuidof(ID3D11Texture2D), (void **)&b));
  UINT x, y, w, h;
  fit(x, y, w, h);
  Constants k = constants(w, h);
  LONG64 n = mark(s, t0);
  // The whole of the game's state is set aside and put back in two calls.
  ID3DDeviceContextState *theirs = 0;
  E.x->SwapDeviceContextState(E.state, &theirs);
  E.x4->Signal(E.f, 2 * n - 1);
  if (gsamples > 1) E.x->ResolveSubresource(E.copy, 0, b, 0, plain(gfmt)); else E.x->CopyResource(E.copy, b);
  b->Release();
  E.x->UpdateSubresource(E.cb, 0, 0, &k, 0, 0);
  if (cursor_had != S->cursor_seq) { cursor_had = S->cursor_seq; E.x->UpdateSubresource(E.cursor, 0, 0, S->pixels, 0, 0); }
  ID3D11ShaderResourceView *v[2] = {E.srv, E.cursrv};
  E.x->IASetPrimitiveTopology(D3D11_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
  E.x->VSSetShader(E.vs, 0, 0);
  E.x->PSSetShaderResources(0, 2, v);
  E.x->PSSetConstantBuffers(0, 1, &E.cb);
  E.x->PSSetSamplers(0, 1, &E.sm);
  E.x->RSSetState(E.ra);
  for (int p = 0; p < 2; p++) {
    if (w != S->outw || h != S->outh) {
      float black = S->ten ? 64 * 64 / 65535.f : 16 / 255.f, grey = S->ten ? 512 * 64 / 65535.f : 128 / 255.f;
      float col[4] = {p ? grey : black, grey, 0, 0};
      E.x->ClearRenderTargetView(E.rtv[s][p], col);
    }
    D3D11_VIEWPORT vp = {(float)(x >> p), (float)(y >> p), (float)(w >> p), (float)(h >> p), 0, 1};
    E.x->OMSetRenderTargets(1, &E.rtv[s][p], 0);
    E.x->RSSetViewports(1, &vp);
    E.x->PSSetShader(E.ps[p], 0, 0);
    E.x->Draw(3, 0);
  }
  ID3D11RenderTargetView *none = 0;
  ID3D11ShaderResourceView *nosrv[2] = {};
  E.x->OMSetRenderTargets(1, &none, 0);
  E.x->PSSetShaderResources(0, 2, nosrv);
  E.x4->Signal(E.f, 2 * n);
  E.x->SwapDeviceContextState(theirs, 0);
  let(theirs);
  return true;
}

// ---------- both ----------

static LONG64 completed() { return T.f ? T.f->GetCompletedValue() : E.f ? E.f->GetCompletedValue() : 2 * number; }

#include "vulkan.h"

// The swap chain's device, 12 first: which API it is.
static UINT device_of(IDXGISwapChain *c, ID3D12Device **d12, ID3D11Device **d11) {
  if (SUCCEEDED(c->GetDevice(__uuidof(ID3D12Device), (void **)d12))) return 12;
  if (SUCCEEDED(c->GetDevice(__uuidof(ID3D11Device), (void **)d11))) return 11;
  return 0;
}
static bool ours(const DXGI_SWAP_CHAIN_DESC &d) {
  HWND w = (HWND)S->hwnd;
  return d.BufferDesc.Width >= 320 && known(d.BufferDesc.Format) && (!d.OutputWindow || d.OutputWindow == w || IsChild(w, d.OutputWindow));
}
static void describe(const DXGI_SWAP_CHAIN_DESC &d, UINT api) {
  S->w = gw = d.BufferDesc.Width, S->h = gh = d.BufferDesc.Height, S->fmt = gfmt = d.BufferDesc.Format, S->api = api;
  gsamples = d.SampleDesc.Count;
  InterlockedIncrement(&S->changed);
}
static bool take(IDXGISwapChain *c, LONG64 t0) {
  if (c != chain && chain && t0 - chain_at < qpf / 2) return false; // another one, while ours still shows
  DXGI_SWAP_CHAIN_DESC d;
  if (FAILED(c->GetDesc(&d))) return false;
  bool same = c == chain && d.BufferDesc.Width == gw && d.BufferDesc.Height == gh && d.BufferDesc.Format == gfmt && d.SampleDesc.Count == gsamples;
  if (same) chain_at = t0;
  if (t0 < nextt) return false;
  LONG64 step = qpf / S->fps; // on the show's grid; a late frame starts it again
  if (!same || (!T.d && !E.d)) {
    if (!ours(d)) return false;
    // Made for another size, format or device: let go of once the GPU is done with it.
    if (completed() < 2 * number) return false;
    ID3D12Device *d12 = 0;
    ID3D11Device *d11 = 0;
    UINT api = device_of(c, &d12, &d11);
    bool ok = api != 0;
    if (ok) {
      describe(d, api);
      if (T.d && T.d != d12) drop12();
      if (E.d && E.d != d11) drop11();
      ok = api == 12 ? (T.d || make12(d12)) && copy12() : (E.d || make11(d11)) && copy11();
    }
    let(d12); let(d11);
    if (!ok) { if (!S->err) { S->errline = __LINE__; S->err = E_FAIL; } return false; }
    chain = c, chain_at = t0;
  }
  bool ok = T.d ? take12(c, t0) : take11(c, t0);
  if (ok) nextt = nextt + step < t0 ? t0 + step / 2 : nextt + step;
  return ok;
}
static void picture(IDXGISwapChain *c, UINT flags) {
  if (flags & DXGI_PRESENT_TEST) return;
  InterlockedIncrement64(&S->presents);
  if (S->state == STARTED) {
    DXGI_SWAP_CHAIN_DESC d;
    if (FAILED(c->GetDesc(&d)) || !ours(d)) return;
    ID3D12Device *d12 = 0;
    ID3D11Device *d11 = 0;
    UINT api = device_of(c, &d12, &d11);
    if (d12) d12->GetAdapterLuid(&S->luid);
    if (d11) {
      IDXGIDevice *x;
      IDXGIAdapter *a;
      DXGI_ADAPTER_DESC ad;
      if (SUCCEEDED(d11->QueryInterface(__uuidof(IDXGIDevice), (void **)&x))) {
        if (SUCCEEDED(x->GetAdapter(&a))) { a->GetDesc(&ad); S->luid = ad.AdapterLuid; a->Release(); } else api = 0;
        x->Release();
      }
    }
    let(d12); let(d11);
    if (api) { describe(d, api); InterlockedCompareExchange(&S->state, DESCRIBED, STARTED); }
  } else if (S->state == READY && S->on && !S->err) {
    LONG64 t = qpc();
    take(c, t);
    t = qpc() - t;
    S->ticks += t;
    if (t > S->maxticks) S->maxticks = t;
  }
}
// One picture at a time: a game with several swap chains may present them from several threads.
static volatile LONG taking;
static void seen(IDXGISwapChain *c, UINT flags) {
  if (InterlockedCompareExchange(&taking, 1, 0)) return;
  picture(c, flags);
  InterlockedExchange(&taking, 0);
}
static HRESULT WINAPI hPresent(IDXGISwapChain *c, UINT a, UINT f) {
  InterlockedIncrement(&inside);
  if (running) seen(c, f);
  InterlockedDecrement(&inside);
  return oPresent(c, a, f);
}
static HRESULT WINAPI hPresent1(IDXGISwapChain1 *c, UINT a, UINT f, const DXGI_PRESENT_PARAMETERS *p) {
  InterlockedIncrement(&inside);
  if (running) seen(c, f);
  InterlockedDecrement(&inside);
  return oPresent1(c, a, f, p);
}
static void WINAPI hExec(ID3D12CommandQueue *q, UINT n, ID3D12CommandList *const *l) {
  if (running && q != queue) {
    D3D12_COMMAND_QUEUE_DESC d;
    q->GetDesc(&d);
    if (d.Type == D3D12_COMMAND_LIST_TYPE_DIRECT) queue = q;
  }
  oExec(q, n, l);
}

static void *swap(void **v, int i, void *f) {
  DWORD o;
  if (!VirtualProtect(v + i, sizeof(void *), PAGE_EXECUTE_READWRITE, &o)) return 0;
  void *r = InterlockedExchangePointer(v + i, f);
  VirtualProtect(v + i, sizeof(void *), o, &o);
  return r;
}
// Objects of our own, for the tables their methods are called through (one per class, shared with the game's).
static bool tables() {
  if (vChain && (vQueue || !GetModuleHandleA("d3d12.dll"))) return true;
  auto cf = (HRESULT(WINAPI *)(REFIID, void **))GetProcAddress(GetModuleHandleA("dxgi.dll"), "CreateDXGIFactory1");
  TRY(cf ? S_OK : E_NOINTERFACE);
  IDXGIFactory2 *f;
  TRY(cf(__uuidof(IDXGIFactory2), (void **)&f));
  IUnknown *on = 0;
  ID3D12CommandQueue *q = 0;
  if (auto cd = (HRESULT(WINAPI *)(IUnknown *, D3D_FEATURE_LEVEL, REFIID, void **))GetProcAddress(GetModuleHandleA("d3d12.dll"), "D3D12CreateDevice")) {
    ID3D12Device *d;
    if (SUCCEEDED(cd(0, D3D_FEATURE_LEVEL_11_0, __uuidof(ID3D12Device), (void **)&d))) {
      D3D12_COMMAND_QUEUE_DESC qd = {D3D12_COMMAND_LIST_TYPE_DIRECT};
      if (SUCCEEDED(d->CreateCommandQueue(&qd, __uuidof(ID3D12CommandQueue), (void **)&q))) on = q;
      d->Release();
    }
  }
  if (!on) {
    auto cd = (PFN_D3D11_CREATE_DEVICE)GetProcAddress(GetModuleHandleA("d3d11.dll"), "D3D11CreateDevice");
    TRY(cd ? S_OK : E_NOINTERFACE);
    ID3D11Device *d;
    TRY(cd(0, D3D_DRIVER_TYPE_HARDWARE, 0, 0, 0, 0, D3D11_SDK_VERSION, &d, 0, 0));
    on = d;
  }
  DXGI_SWAP_CHAIN_DESC1 sd = {16, 16, DXGI_FORMAT_B8G8R8A8_UNORM};
  sd.SampleDesc.Count = 1, sd.BufferUsage = DXGI_USAGE_RENDER_TARGET_OUTPUT, sd.BufferCount = 2;
  sd.SwapEffect = DXGI_SWAP_EFFECT_FLIP_SEQUENTIAL, sd.AlphaMode = DXGI_ALPHA_MODE_PREMULTIPLIED;
  IDXGISwapChain1 *c;
  HRESULT h = f->CreateSwapChainForComposition(on, &sd, 0, &c);
  if (SUCCEEDED(h)) {
    vChain = *(void ***)c;
    oPresent = (PresentF)vChain[8];
    oPresent1 = (Present1F)vChain[22];
    if (q) { vQueue = *(void ***)q; oExec = (ExecF)vQueue[10]; }
    c->Release();
  }
  on->Release();
  f->Release();
  TRY(h);
  return true;
}
// Only what is still ours is put back: another program that hooked after us keeps its own, and calls into ours, which
// then only pass on. The same the other way: ours still in the table (left there so) is not put over itself.
static struct { void ***v; int i; void *mine; void **theirs; } HOOKS[] = {
    {&vQueue, 10, (void *)hExec, (void **)&oExec},
    {&vChain, 22, (void *)hPresent1, (void **)&oPresent1},
    {&vChain, 8, (void *)hPresent, (void **)&oPresent},
};
static LONG left_in; // a bit for each of ours another program's hook still calls

static LONG finish(LONG why) {
  Locked l; // no present of a Vulkan game's is under way
  HANDLE hs[SLOTS + 2] = {(HANDLE)S->fence, (HANDLE)S->host};
  for (int i = 0; i < SLOTS; i++) hs[2 + i] = (HANDLE)S->tex[i];
  for (HANDLE h : hs) if (h) CloseHandle(h);
  InterlockedExchange(&running, 0);
  S->state = OUT_;
  Shared *s = S;
  S = 0;
  UnmapViewOfFile(s);
  return why;
}
static volatile LONG owned;
extern "C" __declspec(dllexport) DWORD WINAPI luch_start(void *section) {
  auto s = (Shared *)MapViewOfFile((HANDLE)section, FILE_MAP_ALL_ACCESS, 0, 0, 0);
  CloseHandle((HANDLE)section);
  if (!s) return 1;
  if (s->size != sizeof(Shared) || InterlockedCompareExchange(&owned, 1, 0)) {
    // Another version's, or another Luch takes this game's pictures already.
    s->errline = __LINE__, s->err = E_ACCESSDENIED, s->state = OUT_;
    UnmapViewOfFile(s);
    return 2;
  }
  S = s;
  LARGE_INTEGER f;
  QueryPerformanceFrequency(&f);
  qpf = f.QuadPart;
  number = nextt = 0, chain = 0, queue = 0;
  for (auto &u : used) u = 0;
  const bool vulkan = vk_here();
  if (!vulkan && !tables()) { finish(0); owned = 0; return 3; }
  InterlockedExchange(&running, 1);
  for (int i = 0; i < 3; i++) {
    auto &h = HOOKS[i];
    if (!vulkan && *h.v && !(left_in & 1 << i)) {
      void *t = swap(*h.v, h.i, h.mine);
      if (t && t != h.mine) *h.theirs = t;
    }
  }
  while (S->state != STOP && WaitForSingleObject((HANDLE)S->host, 5) == WAIT_TIMEOUT);
  for (int i = 2; i >= 0; i--) {
    auto &h = HOOKS[i];
    if (vulkan || !*h.v) continue;
    if ((*h.v)[h.i] == h.mine) { swap(*h.v, h.i, *h.theirs); left_in &= ~(1 << i); } else left_in |= 1 << i;
  }
  InterlockedExchange(&running, 0);
  Sleep(50);
  for (int i = 0; i < 400 && inside; i++) Sleep(5);
  if (!vulkan) for (int i = 0; i < 400 && completed() < 2 * number; i++) Sleep(5);
  { Locked l; vk_drop(); }
  drop12();
  drop11();
  finish(0);
  InterlockedExchange(&owned, 0);
  return 0;
}
BOOL WINAPI DllMain(HINSTANCE h, DWORD r, void *) {
  if (r == DLL_PROCESS_ATTACH) DisableThreadLibraryCalls(h);
  return TRUE;
}
