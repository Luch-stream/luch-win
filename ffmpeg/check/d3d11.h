/* Just enough of d3d11.h for ffdec.c's processor path to build on macOS. */
#pragma once
typedef unsigned int UINT;
typedef struct ID3D11Device ID3D11Device;
typedef struct ID3D11DeviceContext ID3D11DeviceContext;
typedef struct ID3D11VideoDevice ID3D11VideoDevice;
typedef struct ID3D11VideoContext ID3D11VideoContext;
typedef struct ID3D11Texture2D ID3D11Texture2D;
#define D3D11_BIND_DECODER 0x200
#define ID3D11Device_AddRef(d) ((void)(d))
