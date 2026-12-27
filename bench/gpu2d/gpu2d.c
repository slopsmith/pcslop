/* Times 2D and mixed 2D/3D work on a guest's graphics driver through GDI and
   Direct3D 9 and prints the rates on COM1. Runs on Windows XP and later. */
#define INITGUID
#include <windows.h>
#include <d3d9.h>

int sprintf(char *, const char *, ...);

enum { MS = 1500, W = 800, H = 600, T = 256 };

typedef struct { float x, y, z, w; DWORD c; float u, v; } Vertex;
#define FVF (D3DFVF_XYZRHW | D3DFVF_DIFFUSE | D3DFVF_TEX1)

static HANDLE com;
static HWND win;
static HDC screen, dib_dc, ddb_dc;
static DWORD *dib_bits;
static BITMAPINFO bmi;
static IDirect3DDevice9 *d;
static IDirect3DSurface9 *back, *off, *off2, *sys, *sys_rt, *level;
static IDirect3DTexture9 *tex, *copy;
static unsigned n;

static void say(const char *s) {
    DWORD done;
    WriteFile(com, s, lstrlenA(s), &done, 0);
}

static void gdi_done(void) {
    GdiFlush();
    GetPixel(screen, 5, 5);
}

static void d3d_done(void) {
    D3DLOCKED_RECT l;
    d->lpVtbl->GetRenderTargetData(d, back, sys_rt);
    sys_rt->lpVtbl->LockRect(sys_rt, &l, 0, D3DLOCK_READONLY);
    sys_rt->lpVtbl->UnlockRect(sys_rt);
}

static void fill_small(void) {
    RECT r = {(n * 37) % 760, (n * 23) % 580, 0, 0};
    r.right = r.left + 32, r.bottom = r.top + 16;
    SetBkColor(screen, n * 0x10305);
    ExtTextOutA(screen, 0, 0, ETO_OPAQUE, &r, 0, 0, 0);
}

static void fill_large(void) {
    RECT r = {0, 0, W, H};
    SetBkColor(screen, n * 0x10305);
    ExtTextOutA(screen, 0, 0, ETO_OPAQUE, &r, 0, 0, 0);
}

static void scroll(void) { BitBlt(screen, 0, 0, W, H - 16, screen, 0, 16, SRCCOPY); }
static void bitmap(void) { BitBlt(screen, (n * 37) % (W - T), (n * 23) % (H - T), T, T, ddb_dc, 0, 0, SRCCOPY); }
static void invert(void) { BitBlt(screen, (n * 37) % (W - T), (n * 23) % (H - T), T, T, 0, 0, 0, DSTINVERT); }

static void upload(void) {
    dib_bits[n % (T * T)] = n;
    BitBlt(screen, (n * 37) % (W - T), (n * 23) % (H - T), T, T, dib_dc, 0, 0, SRCCOPY);
}

static void text(void) {
    SetBkColor(screen, 0xffffff);
    TextOutA(screen, (n * 7) % 300, (n * 16) % 580, "The quick brown fox jumps over the lazy dog 0123456789", 54);
}

static void color_fill(void) {
    RECT r = {n % 64, n % 64, n % 64 + T, n % 64 + T};
    d->lpVtbl->ColorFill(d, back, &r, n * 0x10305);
}

static void surface_copy(void) {
    RECT s = {0, 0, T, T}, t = {n % 512, n % 256, n % 512 + T, n % 256 + T};
    d->lpVtbl->StretchRect(d, off, &s, back, &t, D3DTEXF_NONE);
}

static void surface_upload(void) {
    RECT s = {0, 0, 64, 64};
    POINT p = {(n % 4) * 64, (n / 4 % 4) * 64};
    d->lpVtbl->UpdateSurface(d, sys, &s, off, &p);
}

static void sprite(float x, float y, float s, DWORD c) {
    Vertex q[4] = {{x, y, .5f, 1, c, 0, 0}, {x + s, y, .5f, 1, c, 1, 0}, {x, y + s, .5f, 1, c, 0, 1}, {x + s, y + s, .5f, 1, c, 1, 1}};
    d->lpVtbl->DrawPrimitiveUP(d, D3DPT_TRIANGLESTRIP, 2, q, sizeof(Vertex));
}

/* Draws, with `uploads` updates of the texture they sample in between. */
static void frame(int draws, int uploads) {
    d->lpVtbl->Clear(d, 0, 0, D3DCLEAR_TARGET, n * 0x10305, 1, 0);
    d->lpVtbl->BeginScene(d);
    d->lpVtbl->SetTexture(d, 0, (void *)tex);
    for (int i = 0; i < draws; i++) {
        if (uploads && i % (draws / uploads) == 0) {
            RECT s = {0, 0, 64, 64};
            POINT p = {(i % 4) * 64, (n % 4) * 64};
            d->lpVtbl->UpdateSurface(d, sys, &s, level, &p);
        }
        sprite((i * 37 + n) % 800, (i * 53) % 540, 200, 0x80ffffff);
    }
    d->lpVtbl->EndScene(d);
}

static void draws_only(void) { frame(100, 0); d->lpVtbl->Present(d, 0, 0, 0, 0); }
static void draws_uploads(void) { frame(100, 10); d->lpVtbl->Present(d, 0, 0, 0, 0); }

static void post_process(void) {
    IDirect3DSurface9 *s;
    copy->lpVtbl->GetSurfaceLevel(copy, 0, &s);
    frame(50, 0);
    for (int i = 0; i < 4; i++) {
        d->lpVtbl->StretchRect(d, back, 0, s, 0, D3DTEXF_NONE);
        d->lpVtbl->BeginScene(d);
        d->lpVtbl->SetTexture(d, 0, (void *)copy);
        sprite(0, 0, 512, 0x80ffffff);
        d->lpVtbl->EndScene(d);
    }
    d->lpVtbl->SetTexture(d, 0, 0);
    s->lpVtbl->Release(s);
    d->lpVtbl->Present(d, 0, 0, 0, 0);
}

static void read_back(void) {
    frame(10, 0);
    d3d_done();
}

static void run(const char *name, void (*op)(void), void (*done)(void)) {
    char b[128];
    DWORD start;
    sprintf(b, "begin %s\r\n", name);
    say(b);
    Sleep(200);
    start = GetTickCount();
    for (n = 0; GetTickCount() - start < MS; n++) op();
    done();
    start = GetTickCount() - start;
    sprintf(b, "end %s: %u in %lu ms, %lu per s\r\n", name, n, start, (unsigned long)((double)n * 1000 / start));
    say(b);
    Sleep(300);
}

static int direct3d(void) {
    IDirect3D9 *d3 = Direct3DCreate9(D3D_SDK_VERSION);
    D3DPRESENT_PARAMETERS pp = {0};
    HRESULT h;
    pp.Windowed = 1;
    pp.SwapEffect = D3DSWAPEFFECT_COPY;
    pp.BackBufferFormat = D3DFMT_X8R8G8B8;
    pp.BackBufferWidth = W, pp.BackBufferHeight = H;
    pp.PresentationInterval = D3DPRESENT_INTERVAL_IMMEDIATE;
    if (!d3) return 0;
    h = d3->lpVtbl->CreateDevice(d3, 0, D3DDEVTYPE_HAL, win, D3DCREATE_HARDWARE_VERTEXPROCESSING, &pp, &d);
    if (h) {
        char b[64];
        sprintf(b, "no device %08lx\r\n", h);
        say(b);
        return 0;
    }
    d->lpVtbl->GetBackBuffer(d, 0, 0, D3DBACKBUFFER_TYPE_MONO, &back);
    d->lpVtbl->CreateOffscreenPlainSurface(d, T, T, D3DFMT_X8R8G8B8, D3DPOOL_DEFAULT, &off, 0);
    d->lpVtbl->CreateOffscreenPlainSurface(d, T, T, D3DFMT_X8R8G8B8, D3DPOOL_SYSTEMMEM, &sys, 0);
    d->lpVtbl->CreateOffscreenPlainSurface(d, W, H, D3DFMT_X8R8G8B8, D3DPOOL_SYSTEMMEM, &sys_rt, 0);
    d->lpVtbl->CreateTexture(d, T, T, 1, 0, D3DFMT_X8R8G8B8, D3DPOOL_DEFAULT, &tex, 0);
    d->lpVtbl->CreateTexture(d, W, H, 1, D3DUSAGE_RENDERTARGET, D3DFMT_X8R8G8B8, D3DPOOL_DEFAULT, &copy, 0);
    tex->lpVtbl->GetSurfaceLevel(tex, 0, &level);
    d->lpVtbl->SetFVF(d, FVF);
    d->lpVtbl->SetRenderState(d, D3DRS_CULLMODE, D3DCULL_NONE);
    d->lpVtbl->SetRenderState(d, D3DRS_ZENABLE, 0);
    d->lpVtbl->SetRenderState(d, D3DRS_LIGHTING, 0);
    d->lpVtbl->SetRenderState(d, D3DRS_ALPHABLENDENABLE, 1);
    d->lpVtbl->SetRenderState(d, D3DRS_SRCBLEND, D3DBLEND_SRCALPHA);
    d->lpVtbl->SetRenderState(d, D3DRS_DESTBLEND, D3DBLEND_INVSRCALPHA);
    return 1;
}

void start(void) {
    com = CreateFileA("COM1", GENERIC_WRITE, 0, 0, OPEN_EXISTING, 0, 0);
    win = CreateWindowExA(WS_EX_TOPMOST, "STATIC", "gpu2d", WS_POPUP | WS_VISIBLE, 0, 0, W, H, 0, 0, 0, 0);
    screen = GetDC(win);
    bmi.bmiHeader.biSize = sizeof bmi.bmiHeader;
    bmi.bmiHeader.biWidth = T, bmi.bmiHeader.biHeight = -T;
    bmi.bmiHeader.biPlanes = 1, bmi.bmiHeader.biBitCount = 32;
    dib_dc = CreateCompatibleDC(screen);
    SelectObject(dib_dc, CreateDIBSection(screen, &bmi, 0, (void **)&dib_bits, 0, 0));
    for (int i = 0; i < T * T; i++) dib_bits[i] = i * 0x10203;
    ddb_dc = CreateCompatibleDC(screen);
    SelectObject(ddb_dc, CreateCompatibleBitmap(screen, T, T));
    BitBlt(ddb_dc, 0, 0, T, T, dib_dc, 0, 0, SRCCOPY);
    run("gdi fill 32x16", fill_small, gdi_done);
    run("gdi fill 800x600", fill_large, gdi_done);
    run("gdi scroll 800x584", scroll, gdi_done);
    run("gdi bitmap 256x256", bitmap, gdi_done);
    run("gdi upload 256x256", upload, gdi_done);
    run("gdi invert 256x256", invert, gdi_done);
    run("gdi text", text, gdi_done);
    if (direct3d()) {
        run("d3d fill 256x256", color_fill, d3d_done);
        run("d3d copy 256x256", surface_copy, d3d_done);
        run("d3d upload 64x64", surface_upload, d3d_done);
        run("d3d frame", draws_only, d3d_done);
        run("d3d frame with 10 uploads", draws_uploads, d3d_done);
        run("d3d frame with 4 screen copies", post_process, d3d_done);
        run("d3d frame read back", read_back, d3d_done);
    }
    say("done\r\n");
    ExitProcess(0);
}
