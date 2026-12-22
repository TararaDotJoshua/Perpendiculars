# Software from others

Perpendiculars itself is under the [GPL 3.0](LICENSE). This repository contains only these things from others:

- `firmware/edk2.patch` changes parts of [EDK2](https://github.com/tianocore/edk2) (BSD-2-Clause-Patent).
- `firmware/keys/` has Microsoft's public certificates for Secure Boot, and our own public platform key.
- `graphics/*.patch` change MoltenVK and SPIRV-Cross (Apache 2.0) and vkd3d-proton (LGPL 2.1 or later). Our changes are
  under the licence of what they change. The last one also contains files of directx-native (Apache 2.0).

The app that can be downloaded also contains these. The versions of the graphics libraries are those of
[UTM 5.0.9](https://github.com/utmapp/UTM/releases/tag/v5.0.9-2), and `scripts/graphics.sh` takes them from there unchanged,
except for the place where the render server looks for libraries. `scripts/build-graphics.sh` builds MoltenVK and vkd3d-proton
with our changes, and takes Mesa's OpenGL for Windows as it is.

| Part | Job | Licence | Source |
|---|---|---|---|
| DXMT | Direct3D 11 on Metal | [LGPL 2.1 or later](licenses/DXMT.txt) ([text](licenses/LGPL-2.1.txt)) | [utmapp/dxmt at 1fe2e75](https://github.com/utmapp/dxmt/tree/1fe2e752c98207518a99c9322482f63ebb9f0232), also attached to each release |
| LLVM, inside DXMT | Translates shaders | [Apache 2.0 with exceptions](licenses/LLVM.txt) | [llvm/llvm-project](https://github.com/llvm/llvm-project) |
| virglrenderer and its render server | Runs the graphics work of guests | [MIT](licenses/virglrenderer.txt) | [utmapp/virglrenderer at dd0652b](https://github.com/utmapp/virglrenderer/tree/dd0652b13e589c4c124ea79123a3adcd85173f4f) |
| MoltenVK, with SPIRV-Cross | Vulkan on Metal | [Apache 2.0](licenses/MoltenVK.txt) | [utmapp/MoltenVK at b5680e3](https://github.com/utmapp/MoltenVK/tree/b5680e33d7dca891667adea0b4c35ffe905d1a66) and [utmapp/SPIRV-Cross at 84173e8](https://github.com/utmapp/SPIRV-Cross/tree/84173e8d2ba913b65276062d90e8c19dcbc0136d), with our patches |
| vkd3d-proton, with dxil-spirv and dxbc-spirv | Direct3D 12 on Vulkan | [LGPL 2.1 or later, and MIT](licenses/vkd3d-proton.txt) ([text](licenses/LGPL-2.1.txt)) | [HansKristian-Work/vkd3d-proton at 16ff748](https://github.com/HansKristian-Work/vkd3d-proton/tree/16ff748bd71a8662ac993fdf66f79370357608c4), with our patch, also attached to each release |
| Mesa's Zink (`mesadrv-*.dll`) | OpenGL for Windows on Vulkan | [MIT](licenses/Mesa.txt) | [Mesa 26.3.2](https://gitlab.freedesktop.org/mesa/mesa/-/tree/mesa-26.3.2), built by [mmozeiko/build-mesa](https://github.com/mmozeiko/build-mesa/tree/26.3.2) |
| KosmicKrisp, from Mesa | Another Vulkan on Metal | [MIT](licenses/Mesa.txt) | [osy/mesa at eed3e1d](https://gitlab.freedesktop.org/osy/mesa/-/tree/eed3e1d9bff9eb38890e0f241e87846cdd729fdf) |
| ANGLE (`EGL`, `GLESv2`) | OpenGL ES on Metal | [BSD-3-Clause](licenses/ANGLE.txt) | [utmapp/WebKit at ed78ab6](https://github.com/utmapp/WebKit/tree/ed78ab6e1a37f4f11583a0bd038f22ec91f3ff10), in `Source/ThirdParty/ANGLE` |
| libepoxy | Finds OpenGL functions | [MIT](licenses/libepoxy.txt) | [utmapp/libepoxy at bf98587](https://github.com/utmapp/libepoxy/tree/bf98587477fe68d07b93319ece7b40a7d0e2eabe) |
| Vulkan Loader | Finds Vulkan drivers | [Apache 2.0](licenses/Vulkan-Loader.txt) | [osy/Vulkan-Loader at 6df8690](https://github.com/osy/Vulkan-Loader/tree/6df86907be582927507637f3f6003ea58bc34517) |
| Zstandard | Compression | [BSD-3-Clause](licenses/zstd.txt) | [facebook/zstd 1.5.2](https://github.com/facebook/zstd/tree/v1.5.2) |
| `viogpu3d` | Graphics driver for Windows, signed by Microsoft | [BSD-2-Clause](licenses/viogpu-wddm.txt), with parts of Mesa (MIT) | [utmapp/viogpu-wddm 0.6](https://github.com/utmapp/viogpu-wddm/tree/v0.6) |
| EDK2 | UEFI firmware | [BSD-2-Clause-Patent](licenses/EDK2.txt) | [edk2-stable202611](https://github.com/tianocore/edk2/tree/edk2-stable202611), with our patch |
| libtpms | The TPM | [BSD-3-Clause and TCG](licenses/libtpms.txt) | [stefanberger/libtpms 0.10.3](https://github.com/stefanberger/libtpms/tree/v0.10.3) |
| OpenSSL | Cryptography for the TPM | [Apache 2.0](licenses/OpenSSL.txt) | [OpenSSL 3](https://github.com/openssl/openssl) |

DXMT, vkd3d-proton and the other graphics libraries are separate files in `Contents/Resources/graphics`. You can replace them with your own
builds, and then have to sign the app again with `codesign --force --deep --sign -` and the entitlements in `crates/perp-vm-hv`.

The Rust packages that are compiled in are listed in `Cargo.lock`. `licenses/rust.txt` has their licence texts.

The wordmark is set in [Space Grotesk](https://github.com/floriankarsten/space-grotesk) (SIL Open Font License 1.1).

Windows is not included, and neither is macOS or Linux.
