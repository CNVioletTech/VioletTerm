# Compiles GPUI's HLSL shaders with the d3dcompiler_47.dll that ships with Windows,
# so the Windows build can be cross-compiled elsewhere (see GPUI_SHADERS_DIR in
# gpui_renderer_d3d11's build.rs). Nothing is installed.
# Usage: powershell -NoProfile -ExecutionPolicy Bypass -File compile-shaders.ps1 <shaders.hlsl> <output folder>
param([Parameter(Mandatory)][string]$Source, [Parameter(Mandatory)][string]$OutDir)
$ErrorActionPreference = 'Stop'
Add-Type -TypeDefinition @'
using System;
using System.Runtime.InteropServices;
public static class Hlsl {
    [Guid("8BA5FB08-5195-40E2-AC58-0D989C3A0102"), InterfaceType(ComInterfaceType.InterfaceIsIUnknown)]
    interface Blob { [PreserveSig] IntPtr Pointer(); [PreserveSig] UIntPtr Size(); }

    [DllImport("d3dcompiler_47.dll", CharSet = CharSet.Ansi)]
    static extern int D3DCompile(byte[] source, UIntPtr size, string name, IntPtr defines, IntPtr include,
        string entry, string target, uint flags, uint effectFlags, out Blob code, out Blob errors);

    static byte[] Read(Blob blob) {
        var bytes = new byte[(int)blob.Size()];
        Marshal.Copy(blob.Pointer(), bytes, 0, bytes.Length);
        return bytes;
    }

    public static byte[] Compile(byte[] source, string entry, string target) {
        Blob code, errors;
        const uint OptimizationLevel3 = 1u << 15;
        int result = D3DCompile(source, (UIntPtr)source.Length, "shaders.hlsl", IntPtr.Zero, IntPtr.Zero,
            entry, target, OptimizationLevel3, 0, out code, out errors);
        if (result < 0) {
            string text = errors == null ? "" : System.Text.Encoding.ASCII.GetString(Read(errors));
            throw new Exception(entry + ": 0x" + result.ToString("X8") + " " + text);
        }
        return Read(code);
    }
}
'@
New-Item -ItemType Directory -Force $OutDir | Out-Null
$bytes = [IO.File]::ReadAllBytes((Resolve-Path $Source))
$modules = 'quad','opaque_quad','shadow','path_tile','underline','monochrome_sprite','subpixel_sprite','polychrome_sprite'
foreach ($module in $modules) {
    foreach ($stage in @(@('vertex','vs'), @('fragment','ps'))) {
        $code = [Hlsl]::Compile($bytes, "${module}_$($stage[0])", "$($stage[1])_4_1")
        $file = Join-Path (Resolve-Path $OutDir) "${module}_$($stage[1]).cso"
        [IO.File]::WriteAllBytes($file, $code)
        "{0} {1}" -f $code.Length, (Split-Path $file -Leaf)
    }
}
