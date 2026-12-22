// The OpenGL driver of Windows, as far as Windows knows. The real ones are Mesa's, next to it. Arm programs
// and Intel programs load a driver from the same place, so this is a library that looks different to each of
// them. Programs with 32 bits look elsewhere, but the graphics driver has no Vulkan for them, which Mesa
// needs. scripts/build-graphics.sh builds this.

#include <windows.h>
#include <mmsystem.h>

#ifdef __arm64ec__
#define MESA "mesadrv-x64"
#else
#define MESA "mesadrv-arm64"
#endif
#define FORWARD(name) " -export:" #name "=" MESA "." #name

// What Windows wants from a driver for OpenGL.
__attribute__((section(".drectve"), used)) static const char EXPORTS[] =
    FORWARD(DrvCopyContext)
    FORWARD(DrvCreateContext)
    FORWARD(DrvCreateLayerContext)
    FORWARD(DrvDeleteContext)
    FORWARD(DrvDescribeLayerPlane)
    FORWARD(DrvDescribePixelFormat)
    FORWARD(DrvGetLayerPaletteEntries)
    FORWARD(DrvGetProcAddress)
    FORWARD(DrvPresentBuffers)
    FORWARD(DrvRealizeLayerPalette)
    FORWARD(DrvReleaseContext)
    FORWARD(DrvSetCallbackProcs)
    FORWARD(DrvSetContext)
    FORWARD(DrvSetLayerPaletteEntries)
    FORWARD(DrvSetPixelFormat)
    FORWARD(DrvShareLists)
    FORWARD(DrvSwapBuffers)
    FORWARD(DrvSwapLayerBuffers)
    FORWARD(DrvValidateVersion);

// This runs before Mesa gets loaded.
BOOL WINAPI DllMain(HINSTANCE library, DWORD reason, void *reserved) {
    (void)library, (void)reserved;
    if (reason == DLL_PROCESS_ATTACH) {
        // Mesa offers OpenGL 3.3, because some small parts of newer versions are missing. Programs that
        // need a newer one would not start at all, so this asks for the newest.
        const char *name = "MESA_GL_VERSION_OVERRIDE";
        if (!GetEnvironmentVariableA(name, NULL, 0) && GetLastError() == ERROR_ENVVAR_NOT_FOUND)
            SetEnvironmentVariableA(name, "4.6COMPAT");
        // The graphics driver waits for the Mac in short sleeps. Windows stretches each to 16 ms unless a
        // program asks for less, and a picture that takes 4 ms then takes 33.
        timeBeginPeriod(1);
    }
    return TRUE;
}
