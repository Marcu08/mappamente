# Embeds assets/mappamente.ico into a Windows executable.
# Usage: .\embed-icon.ps1 -Exe .\Mappamente.exe -Icon .\assets\mappamente.ico

[CmdletBinding()]
param(
    [Parameter(Mandatory)][string]$Exe,
    [Parameter(Mandatory)][string]$Icon
)

$ErrorActionPreference = 'Stop'

Add-Type @'
using System;
using System.Runtime.InteropServices;

public static class MappamenteResourceUpdate
{
    [DllImport("kernel32.dll", SetLastError = true, CharSet = CharSet.Unicode)]
    public static extern IntPtr BeginUpdateResource(string fileName, bool deleteExistingResources);

    [DllImport("kernel32.dll", SetLastError = true)]
    public static extern bool UpdateResource(
        IntPtr update,
        IntPtr type,
        IntPtr name,
        ushort language,
        [In] byte[] data,
        uint dataSize);

    [DllImport("kernel32.dll", SetLastError = true)]
    public static extern bool EndUpdateResource(IntPtr update, bool discard);
}
'@

$exePath = (Resolve-Path $Exe).Path
$iconPath = (Resolve-Path $Icon).Path
$bytes = [System.IO.File]::ReadAllBytes($iconPath)
if ($bytes.Length -lt 6) {
    throw "Invalid icon file: $iconPath"
}

$count = [BitConverter]::ToUInt16($bytes, 4)
if ($count -eq 0 -or $bytes.Length -lt (6 + $count * 16)) {
    throw "The icon has no usable images: $iconPath"
}

$images = @()
for ($index = 0; $index -lt $count; $index++) {
    $offset = 6 + $index * 16
    $length = [BitConverter]::ToUInt32($bytes, $offset + 8)
    $imageOffset = [BitConverter]::ToUInt32($bytes, $offset + 12)
    if ($imageOffset + $length -gt $bytes.Length) {
        throw "Corrupt icon entry $index in $iconPath"
    }
    $data = New-Object byte[] $length
    [Array]::Copy($bytes, $imageOffset, $data, 0, $length)
    $images += [pscustomobject]@{
        Width      = $bytes[$offset]
        Height     = $bytes[$offset + 1]
        ColorCount = $bytes[$offset + 2]
        Reserved   = $bytes[$offset + 3]
        Planes     = [BitConverter]::ToUInt16($bytes, $offset + 4)
        BitCount   = [BitConverter]::ToUInt16($bytes, $offset + 6)
        Length     = $length
        Data       = $data
    }
}

$update = [MappamenteResourceUpdate]::BeginUpdateResource($exePath, $false)
if ($update -eq [IntPtr]::Zero) {
    throw "BeginUpdateResource failed for $exePath (error $([Runtime.InteropServices.Marshal]::GetLastWin32Error()))"
}

try {
    for ($index = 0; $index -lt $images.Count; $index++) {
        $id = $index + 1
        $image = $images[$index]
        $ok = [MappamenteResourceUpdate]::UpdateResource(
            $update,
            [IntPtr]3,          # RT_ICON
            [IntPtr]$id,
            0,
            $image.Data,
            [uint32]$image.Length)
        if (-not $ok) {
            throw "UpdateResource RT_ICON $id failed (error $([Runtime.InteropServices.Marshal]::GetLastWin32Error()))"
        }
    }

    $group = New-Object byte[] (6 + 14 * $images.Count)
    [Array]::Copy([BitConverter]::GetBytes([uint16]0), 0, $group, 0, 2)
    [Array]::Copy([BitConverter]::GetBytes([uint16]1), 0, $group, 2, 2)
    [Array]::Copy([BitConverter]::GetBytes([uint16]$images.Count), 0, $group, 4, 2)
    $position = 6
    for ($index = 0; $index -lt $images.Count; $index++) {
        $image = $images[$index]
        $group[$position] = $image.Width
        $group[$position + 1] = $image.Height
        $group[$position + 2] = $image.ColorCount
        $group[$position + 3] = $image.Reserved
        [Array]::Copy([BitConverter]::GetBytes([uint16]$image.Planes), 0, $group, $position + 4, 2)
        [Array]::Copy([BitConverter]::GetBytes([uint16]$image.BitCount), 0, $group, $position + 6, 2)
        [Array]::Copy([BitConverter]::GetBytes([uint32]$image.Length), 0, $group, $position + 8, 4)
        [Array]::Copy([BitConverter]::GetBytes([uint16]($index + 1)), 0, $group, $position + 12, 2)
        $position += 14
    }

    $ok = [MappamenteResourceUpdate]::UpdateResource(
        $update,
        [IntPtr]14,         # RT_GROUP_ICON
        [IntPtr]1,
        0,
        $group,
        [uint32]$group.Length)
    if (-not $ok) {
        throw "UpdateResource RT_GROUP_ICON failed (error $([Runtime.InteropServices.Marshal]::GetLastWin32Error()))"
    }
}
catch {
    [MappamenteResourceUpdate]::EndUpdateResource($update, $true) | Out-Null
    throw
}

if (-not [MappamenteResourceUpdate]::EndUpdateResource($update, $false)) {
    throw "EndUpdateResource failed for $exePath (error $([Runtime.InteropServices.Marshal]::GetLastWin32Error()))"
}

# Re-open the PE and prove that the resource directory contains both RT_ICON
# and RT_GROUP_ICON. EndUpdateResource can fail silently for some malformed
# inputs, and a package without an icon must not be produced.
function Get-PeResourceTypes {
    param([Parameter(Mandatory)][string]$Path)

    $peBytes = [IO.File]::ReadAllBytes($Path)
    if ($peBytes.Length -lt 0x40) {
        throw "PE file is too small: $Path"
    }
    $peOffset = [BitConverter]::ToInt32($peBytes, 0x3C)
    if ($peOffset -lt 0 -or ($peOffset + 0x18) -gt $peBytes.Length) {
        throw "Invalid PE header offset: $Path"
    }
    if ([BitConverter]::ToUInt32($peBytes, $peOffset) -ne 0x00004550) {
        throw "Invalid PE signature: $Path"
    }

    $coff = $peOffset + 4
    $sectionCount = [BitConverter]::ToUInt16($peBytes, $coff + 2)
    $optionalSize = [BitConverter]::ToUInt16($peBytes, $coff + 16)
    $optional = $coff + 20
    $magic = [BitConverter]::ToUInt16($peBytes, $optional)
    if ($magic -eq 0x20B) {
        $dataDirectory = $optional + 112
    }
    elseif ($magic -eq 0x10B) {
        $dataDirectory = $optional + 96
    }
    else {
        throw "Unsupported PE optional header: $Path"
    }

    $resourceRva = [BitConverter]::ToUInt32($peBytes, $dataDirectory + 16)
    $resourceSize = [BitConverter]::ToUInt32($peBytes, $dataDirectory + 20)
    if ($resourceRva -eq 0 -or $resourceSize -eq 0) {
        return @()
    }

    $sectionTable = $optional + $optionalSize
    $resourceOffset = -1
    for ($index = 0; $index -lt $sectionCount; $index++) {
        $section = $sectionTable + 40 * $index
        $virtualSize = [BitConverter]::ToUInt32($peBytes, $section + 8)
        $virtualAddress = [BitConverter]::ToUInt32($peBytes, $section + 12)
        $rawSize = [BitConverter]::ToUInt32($peBytes, $section + 16)
        $rawPointer = [BitConverter]::ToUInt32($peBytes, $section + 20)
        $span = [Math]::Max($virtualSize, $rawSize)
        if ($resourceRva -ge $virtualAddress -and $resourceRva -lt ($virtualAddress + $span)) {
            $resourceOffset = $rawPointer + ($resourceRva - $virtualAddress)
            break
        }
    }
    if ($resourceOffset -lt 0 -or ($resourceOffset + 16) -gt $peBytes.Length) {
        throw "Cannot map the PE resource directory: $Path"
    }

    $named = [BitConverter]::ToUInt16($peBytes, $resourceOffset + 12)
    $ids = [BitConverter]::ToUInt16($peBytes, $resourceOffset + 14)
    $types = @()
    for ($index = 0; $index -lt ($named + $ids); $index++) {
        $entry = $resourceOffset + 16 + 8 * $index
        if (($entry + 8) -gt $peBytes.Length) {
            throw "Truncated PE resource directory: $Path"
        }
        $name = [BitConverter]::ToUInt32($peBytes, $entry)
        if (($name -band 0x80000000) -eq 0) {
            $types += [int]$name
        }
    }
    return $types
}

$resourceTypes = @(Get-PeResourceTypes -Path $exePath)
if (-not ($resourceTypes -contains 3) -or -not ($resourceTypes -contains 14)) {
    throw "Icon resources missing after update in ${exePath}: [$($resourceTypes -join ', ')]"
}

Write-Host "Embedded and verified RT_ICON/RT_GROUP_ICON ($($images.Count) image(s)) in $exePath"
