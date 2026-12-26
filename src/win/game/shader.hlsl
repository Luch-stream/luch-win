// The game's picture into NV12 (BT.709, limited) or P010 (BT.2020 PQ, limited), scaled, the pointer drawn over it.
// Compiled by Luch (d3dcompiler_47, part of Windows) and handed to the DLL as bytecode.
cbuffer C : register(b0) {
  float4 cur;     // the pointer's place in the picture, 0..1: x, y, width, height
  uint2 cursize;  // its picture's size; 0: none
  uint from;      // 0 SDR, 1 PQ BT.2020, 2 linear scRGB
  uint ten;       // the output: 1 PQ
  float white;    // nits of SDR white
  float3 pad;
  float2 quarter; // a quarter of a chroma sample, in the source's 0..1
  float2 pad2;
};
Texture2D src : register(t0);
StructuredBuffer<uint> pointer_ : register(t1);
SamplerState sm : register(s0);

struct V { float4 p : SV_Position; float2 t : T; };
V vs(uint i : SV_VertexID) {
  V v;
  v.t = float2(i == 1 ? 2 : 0, i == 2 ? 2 : 0);
  v.p = float4(v.t.x * 2 - 1, 1 - v.t.y * 2, 0, 1);
  return v;
}

static const float3x3 TO2020 = { .627404, .329283, .043313, .069097, .919540, .011362, .016391, .088013, .895595 };
static const float3x3 TO709 = { 1.660491, -.587641, -.072850, -.124550, 1.132900, -.008349, -.018151, -.100579, 1.118730 };

float3 pq(float3 nits) {
  float3 p = pow(saturate(nits / 10000), .1593017578125);
  return pow((.8359375 + 18.8515625 * p) / (1 + 18.6875 * p), 78.84375);
}
float3 from_pq(float3 e) {
  float3 p = pow(saturate(e), 1 / 78.84375);
  return 10000 * pow(max(p - .8359375, 0) / (18.8515625 - 18.6875 * p), 1 / .1593017578125);
}
// SDR's own values as the output has them.
float3 sdr(float3 c) {
  return ten ? pq(mul(TO2020, pow(saturate(c), 2.2)) * white) : saturate(c);
}
float3 picture(float2 t) {
  float3 c = src.SampleLevel(sm, t, 0).rgb;
  if (from == 0) return sdr(c);
  float3 nits = from == 1 ? from_pq(c) : max(mul(TO2020, c) * 80, 0);
  if (ten) return pq(nits);
  // HDR on an SDR stream: SDR's white stays white's place up to 3/4, what is brighter rolls off into the last quarter,
  // the hue kept.
  float3 l = max(mul(TO709, nits) / white, 0);
  float m = max(l.r, max(l.g, l.b));
  if (m > .75) { float x = (m - .75) / .25; l *= (.75 + .25 * x / (1 + x)) / m; }
  return pow(saturate(l), 1 / 2.2);
}
float3 rgb(float2 t) {
  float3 c = picture(t);
  float2 u = (t - cur.xy) / cur.zw;
  if (cursize.x && all(u >= 0) && all(u < 1)) {
    uint2 at = min(uint2(u * cursize), cursize - 1);
    uint p = pointer_[at.y * cursize.x + at.x];
    float a = (p >> 24) / 255.;
    if (a > 0) c = lerp(c, sdr(float3((p >> 16) & 255, (p >> 8) & 255, p & 255) / 255 / a), a);
  }
  return c;
}
float luma_of(float3 c) { return ten ? dot(c, float3(.2627, .6780, .0593)) : dot(c, float3(.2126, .7152, .0722)); }

float luma(V v) : SV_Target {
  float y = luma_of(rgb(v.t));
  return ten ? floor(876 * y + 64.5) * 64 / 65535 : (219 * y + 16) / 255;
}
float2 chroma(V v) : SV_Target {
  float3 c = (rgb(v.t + quarter) + rgb(v.t - quarter) + rgb(v.t + quarter * float2(1, -1)) + rgb(v.t + quarter * float2(-1, 1))) / 4;
  float y = luma_of(c);
  float2 d = float2(c.b - y, c.r - y);
  return ten ? floor(896 * d / float2(1.8814, 1.4746) + 512.5) * 64 / 65535 : (224 * d / float2(1.8556, 1.5748) + 128) / 255;
}
