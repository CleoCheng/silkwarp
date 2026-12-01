# Shared helpers for export-private-config.ps1 and import-private-config.ps1.
#
# Bundle layout (integers are little-endian):
#   "SWPRIV01" (8) | PBKDF2 iterations (4) | salt (16) | IV (16) | AES-256-CBC ciphertext | HMAC-SHA256 (32)
# The plaintext is a zip archive. The AES and HMAC keys are derived from the passphrase with
# PBKDF2-HMAC-SHA256, and the HMAC covers every byte before it (encrypt-then-MAC).
# Works on Windows PowerShell 5.1 (.NET Framework 4.7.2+) and PowerShell 7.

Add-Type -AssemblyName System.IO.Compression

$script:BundleMagic = [Text.Encoding]::ASCII.GetBytes("SWPRIV01")
$script:BundleIterations = 600000
$script:BundleHeaderLength = 44

function Resolve-GitExe {
    $cmd = Get-Command git -CommandType Application -ErrorAction SilentlyContinue | Select-Object -First 1
    if ($cmd) { return $cmd.Path }
    foreach ($p in @("$env:ProgramFiles\Git\cmd\git.exe", "${env:ProgramFiles(x86)}\Git\cmd\git.exe",
            "$env:LOCALAPPDATA\Programs\Git\cmd\git.exe", "$env:ProgramFiles\WorkBuddy\resources\vendor\PortableGit\cmd\git.exe")) {
        if ($p -and (Test-Path -LiteralPath $p)) { return $p }
    }
    throw "git.exe was not found. Install Git for Windows or add it to PATH."
}

# Runs git with UTF-8 stdin/stdout so non-ASCII file names survive on every console code page.
function Invoke-GitText {
    param([string]$Git, [string]$WorkDir, [string[]]$Arguments, [string]$InputText = "")
    $utf8 = New-Object System.Text.UTF8Encoding($false)
    $psi = New-Object System.Diagnostics.ProcessStartInfo
    $psi.FileName = $Git
    $psi.Arguments = ($Arguments | ForEach-Object { '"' + $_.Replace('"', '\"') + '"' }) -join " "
    $psi.WorkingDirectory = $WorkDir
    $psi.UseShellExecute = $false
    $psi.CreateNoWindow = $true
    $psi.RedirectStandardInput = $true
    $psi.RedirectStandardOutput = $true
    $psi.RedirectStandardError = $true
    $psi.StandardOutputEncoding = $utf8
    $proc = [System.Diagnostics.Process]::Start($psi)
    $stderr = $proc.StandardError.ReadToEndAsync()
    if ($InputText) {
        $bytes = $utf8.GetBytes($InputText)
        $proc.StandardInput.BaseStream.Write($bytes, 0, $bytes.Length)
    }
    $proc.StandardInput.Close()
    $text = $proc.StandardOutput.ReadToEnd()
    $proc.WaitForExit()
    [void]$stderr.Result
    return [pscustomobject]@{ ExitCode = $proc.ExitCode; Text = $text }
}

function Resolve-FullPath {
    param([string]$Path)
    return $ExecutionContext.SessionState.Path.GetUnresolvedProviderPathFromPSPath($Path)
}

function ConvertTo-PassphraseBytes {
    param([System.Security.SecureString]$Secure)
    $bstr = [Runtime.InteropServices.Marshal]::SecureStringToBSTR($Secure)
    try { $bytes = [Text.Encoding]::UTF8.GetBytes([Runtime.InteropServices.Marshal]::PtrToStringBSTR($bstr)) }
    finally { [Runtime.InteropServices.Marshal]::ZeroFreeBSTR($bstr) }
    return , $bytes
}

function Get-BundlePassphrase {
    param([System.Security.SecureString]$Passphrase, [switch]$Confirm)
    if (-not $Passphrase) {
        $Passphrase = Read-Host -AsSecureString "Bundle passphrase (at least 8 characters)"
        if ($Confirm) {
            $again = Read-Host -AsSecureString "Repeat the passphrase"
            if ([Convert]::ToBase64String((ConvertTo-PassphraseBytes $Passphrase)) -ne [Convert]::ToBase64String((ConvertTo-PassphraseBytes $again))) {
                throw "The passphrases do not match."
            }
        }
    }
    if ($Passphrase.Length -lt 8) { throw "The passphrase must be at least 8 characters." }
    return , (ConvertTo-PassphraseBytes $Passphrase)
}

function New-BundleKeys {
    param([byte[]]$Password, [byte[]]$Salt, [int]$Iterations)
    $kdf = New-Object System.Security.Cryptography.Rfc2898DeriveBytes -ArgumentList @($Password, $Salt, $Iterations, [System.Security.Cryptography.HashAlgorithmName]::SHA256)
    $master = $kdf.GetBytes(32); $kdf.Dispose()
    $hmac = New-Object System.Security.Cryptography.HMACSHA256 -ArgumentList (, $master)
    $keys = [pscustomobject]@{
        Enc = $hmac.ComputeHash([Text.Encoding]::ASCII.GetBytes("silkwarp-bundle-enc"))
        Mac = $hmac.ComputeHash([Text.Encoding]::ASCII.GetBytes("silkwarp-bundle-mac"))
    }
    $hmac.Dispose()
    return $keys
}

function Protect-BundleBytes {
    param([byte[]]$Plain, [byte[]]$Password)
    $salt = New-Object byte[] 16; $iv = New-Object byte[] 16
    $rng = [System.Security.Cryptography.RandomNumberGenerator]::Create(); $rng.GetBytes($salt); $rng.GetBytes($iv); $rng.Dispose()
    $keys = New-BundleKeys $Password $salt $script:BundleIterations
    $aes = [System.Security.Cryptography.Aes]::Create()
    $aes.Mode = "CBC"; $aes.Padding = "PKCS7"; $aes.Key = $keys.Enc; $aes.IV = $iv
    $encryptor = $aes.CreateEncryptor()
    $cipher = $encryptor.TransformFinalBlock($Plain, 0, $Plain.Length)
    $encryptor.Dispose(); $aes.Dispose()
    $out = New-Object System.IO.MemoryStream
    $out.Write($script:BundleMagic, 0, 8)
    $out.Write([BitConverter]::GetBytes([int]$script:BundleIterations), 0, 4)
    $out.Write($salt, 0, 16); $out.Write($iv, 0, 16); $out.Write($cipher, 0, $cipher.Length)
    $hmac = New-Object System.Security.Cryptography.HMACSHA256 -ArgumentList (, $keys.Mac)
    $tag = $hmac.ComputeHash($out.ToArray()); $hmac.Dispose()
    $out.Write($tag, 0, 32)
    return , $out.ToArray()
}

function Unprotect-BundleBytes {
    param([byte[]]$Data, [byte[]]$Password)
    $h = $script:BundleHeaderLength
    if ($Data.Length -lt $h + 48 -or [Text.Encoding]::ASCII.GetString($Data, 0, 8) -ne "SWPRIV01") {
        throw "This is not a SilkWarp private bundle."
    }
    $iterations = [BitConverter]::ToInt32($Data, 8)
    if ($iterations -lt 100000 -or $iterations -gt 10000000) { throw "Unsupported bundle parameters." }
    $salt = New-Object byte[] 16; [Array]::Copy($Data, 12, $salt, 0, 16)
    $iv = New-Object byte[] 16; [Array]::Copy($Data, 28, $iv, 0, 16)
    $keys = New-BundleKeys $Password $salt $iterations
    $bodyLength = $Data.Length - 32
    $hmac = New-Object System.Security.Cryptography.HMACSHA256 -ArgumentList (, $keys.Mac)
    $expected = $hmac.ComputeHash($Data, 0, $bodyLength); $hmac.Dispose()
    $diff = 0
    for ($i = 0; $i -lt 32; $i++) { $diff = $diff -bor ($expected[$i] -bxor $Data[$bodyLength + $i]) }
    if ($diff -ne 0) { throw "Wrong passphrase, or the bundle was modified or damaged." }
    $aes = [System.Security.Cryptography.Aes]::Create()
    $aes.Mode = "CBC"; $aes.Padding = "PKCS7"; $aes.Key = $keys.Enc; $aes.IV = $iv
    $decryptor = $aes.CreateDecryptor()
    $plain = $decryptor.TransformFinalBlock($Data, $h, $bodyLength - $h)
    $decryptor.Dispose(); $aes.Dispose()
    return , $plain
}

function New-ZipBytes {
    param([object[]]$Items)
    $stream = New-Object System.IO.MemoryStream
    $zip = New-Object System.IO.Compression.ZipArchive -ArgumentList @($stream, [System.IO.Compression.ZipArchiveMode]::Create, $true)
    foreach ($item in $Items) {
        $entryStream = $zip.CreateEntry($item.Name, [System.IO.Compression.CompressionLevel]::Optimal).Open()
        $entryStream.Write($item.Bytes, 0, $item.Bytes.Length); $entryStream.Dispose()
    }
    $zip.Dispose()
    return , $stream.ToArray()
}

function Read-ZipEntries {
    param([byte[]]$Bytes)
    $source = New-Object System.IO.MemoryStream -ArgumentList (, $Bytes)
    $zip = New-Object System.IO.Compression.ZipArchive -ArgumentList @($source, [System.IO.Compression.ZipArchiveMode]::Read)
    $entries = [ordered]@{}
    foreach ($entry in $zip.Entries) {
        if ($entry.FullName.EndsWith("/")) { continue }
        $copy = New-Object System.IO.MemoryStream
        $entryStream = $entry.Open(); $entryStream.CopyTo($copy); $entryStream.Dispose()
        $entries[$entry.FullName] = $copy.ToArray()
    }
    $zip.Dispose()
    return $entries
}

function Get-BytesSha256 {
    param([byte[]]$Bytes)
    $sha = [System.Security.Cryptography.SHA256]::Create()
    $hex = [BitConverter]::ToString($sha.ComputeHash($Bytes)).Replace("-", ""); $sha.Dispose()
    return $hex
}

# Resolves a bundle-relative path below $Base and rejects anything that could escape it.
function Resolve-ChildPath {
    param([string]$Base, [string]$Relative)
    if (-not $Relative -or $Relative -match '(^|[\\/])\.\.([\\/]|$)|^[\\/]|:|[\x00-\x1f]') { throw "Unsafe path in bundle: $Relative" }
    $baseFull = [IO.Path]::GetFullPath($Base).TrimEnd("\") + "\"
    $full = [IO.Path]::GetFullPath($baseFull + $Relative.Replace("/", "\"))
    if (-not $full.StartsWith($baseFull, [StringComparison]::OrdinalIgnoreCase)) { throw "Unsafe path in bundle: $Relative" }
    return $full
}

# OpenSSH refuses private keys and config files that other accounts can read.
function Protect-PrivateFile {
    param([string]$Path)
    $sid = [System.Security.Principal.WindowsIdentity]::GetCurrent().User.Value
    $null = & icacls.exe $Path /inheritance:r /grant:r "*${sid}:(F)"
    if ($LASTEXITCODE -ne 0) { Write-Warning "Could not limit access to $Path to the current user." }
}

function Format-Size {
    param([long]$Bytes)
    if ($Bytes -ge 1MB) { return "{0:N1} MB" -f ($Bytes / 1MB) }
    return "{0:N1} KB" -f ($Bytes / 1KB)
}
