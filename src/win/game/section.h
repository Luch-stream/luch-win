// What Luch and its DLL in a game share: a section whose handle, like the textures' and the fence's, is duplicated
// into the game's process (nothing has a name another program could open). section.rs has the same layout.
#pragma once
#include <windows.h>

#define SLOTS 6        // a game may have three frames waiting on the GPU, and the show keeps one
#define CURSOR 128     // the largest side of the pointer's picture
#define CODE 32768
#define SECTION 98656 // sizeof(Shared), for direct.rs

// Shared::err: a Vulkan game changed its picture's size; Luch comes again with textures of the new one.
#define CHANGED 0x2fffffff

enum State : LONG { STARTED = 0, DESCRIBED = 1, READY = 2, STOP = 3, OUT_ = 4 };

struct Slot {
  LONG64 present;      // QPC at the game's Present
  LONG64 n;            // the picture's number: the fence is 2n-1 once the game's frame is drawn, 2n once ours is
};

struct Shared {
  UINT size;           // sizeof(Shared), checked by the DLL
  volatile LONG state;
  volatile LONG err;   // the DLL's failure (an HRESULT) and its line: it stopped taking pictures
  volatile LONG errline;
  LUID luid;           // of the game's device
  UINT w, h, fmt, api; // of its swap chain: api is 11 or 12, 1 for Vulkan
  volatile LONG changed; // goes up when the four above change
  UINT outw, outh, fps;
  UINT ten;            // P010 in BT.2020 PQ instead of NV12 in BT.709
  UINT screen_hdr;     // the monitor is HDR: the game's 10-bit pictures are PQ then
  float white;         // nits of the desktop's SDR white
  volatile LONG on;    // pictures are wanted now
  UINT64 hwnd;         // the window whose swap chain is taken
  UINT64 tex[SLOTS], fence, host; // handles valid in the game's process; host is Luch's process.
  // The textures are NV12 or P010 of the stream's size; a Vulkan game's its own size and format, for Luch to draw
  volatile LONG busy[SLOTS];      // 1 from the picture's submission until Luch lets go of it
  Slot slot[SLOTS];
  volatile LONG64 presents, taken, nofree, ticks, maxticks; // ticks: time spent in our hook
  // The pointer, as Windows shows it over the game: its place in the window (0..1), its picture's size.
  volatile LONG cursor_on, cursor_seq;
  float cursor[4];
  UINT cursor_w, cursor_h;
  UINT vs, y, uv, pad; // the shaders' lengths, one after another in code
  BYTE code[CODE];
  UINT pixels[CURSOR * CURSOR]; // BGRA
};
