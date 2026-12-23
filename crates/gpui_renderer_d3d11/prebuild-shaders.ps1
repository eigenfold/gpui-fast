# marklore-rust-gpui patch (vendor/PATCHES.md): compiles the generated shader
# source to the `.cso` bytecode a cross build embeds (`src/fast/dxbc`). Run on
# Windows (Windows PowerShell 5.1 or later; uses the system d3dcompiler_47.dll)
# after a shader update:
#
#   powershell -ExecutionPolicy Bypass -File prebuild-shaders.ps1 <OUT_DIR>\rounded_clip_shaders.hlsl
#
# Flags and entry points match `build.rs` and `directx_renderer.rs`
# (D3DCOMPILE_OPTIMIZATION_LEVEL3, vs_4_1 / ps_4_1). The source is copied to
# `src/fast/dxbc/source.hlsl`; `build.rs` embeds the bytecode only while the
# generated source equals it.
param([Parameter(Mandatory = $true)][string]$Source)
$ErrorActionPreference = 'Stop'

Add-Type -TypeDefinition @'
using System;
using System.Runtime.InteropServices;

[ComImport, Guid("8BA5FB08-5195-40e2-AC58-0D989C3A0102"), InterfaceType(ComInterfaceType.InterfaceIsIUnknown)]
public interface ID3DBlob {
    [PreserveSig] IntPtr GetBufferPointer();
    [PreserveSig] UIntPtr GetBufferSize();
}

public static class MarkloreFxc {
    [DllImport("d3dcompiler_47.dll")]
    static extern int D3DCompile(byte[] src, UIntPtr len, [MarshalAs(UnmanagedType.LPStr)] string name,
        IntPtr defines, IntPtr include, [MarshalAs(UnmanagedType.LPStr)] string entry,
        [MarshalAs(UnmanagedType.LPStr)] string target, uint flags1, uint flags2,
        out ID3DBlob code, out ID3DBlob errors);

    const uint OPTIMIZATION_LEVEL3 = 1u << 15;

    public static byte[] Compile(byte[] src, string entry, string target) {
        ID3DBlob code, errors;
        int hr = D3DCompile(src, (UIntPtr)src.Length, "shaders.hlsl", IntPtr.Zero, IntPtr.Zero,
            entry, target, OPTIMIZATION_LEVEL3, 0, out code, out errors);
        if (hr < 0) {
            string msg = errors == null ? "" : Marshal.PtrToStringAnsi(errors.GetBufferPointer());
            throw new Exception(entry + ": D3DCompile failed 0x" + hr.ToString("x8") + " " + msg);
        }
        byte[] bytes = new byte[(int)code.GetBufferSize()];
        Marshal.Copy(code.GetBufferPointer(), bytes, 0, bytes.Length);
        return bytes;
    }
}
'@

$dir = Join-Path $PSScriptRoot 'src\fast\dxbc'
New-Item -ItemType Directory -Force $dir | Out-Null
$src = [System.IO.File]::ReadAllBytes((Resolve-Path $Source))
$modules = 'quad', 'opaque_quad', 'shadow', 'path_tile', 'underline', 'monochrome_sprite', 'subpixel_sprite', 'polychrome_sprite'
foreach ($m in $modules) {
    foreach ($s in @(@('vertex', 'vs', 'vs_4_1'), @('fragment', 'ps', 'ps_4_1'))) {
        $bytes = [MarkloreFxc]::Compile($src, "$($m)_$($s[0])", $s[2])
        [System.IO.File]::WriteAllBytes((Join-Path $dir "$($m)_$($s[1]).cso"), $bytes)
    }
}
[System.IO.File]::WriteAllBytes((Join-Path $dir 'source.hlsl'), $src)
Write-Output "16 shaders written to $dir"
