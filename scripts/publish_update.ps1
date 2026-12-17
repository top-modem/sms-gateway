param(
    [Parameter(Mandatory = $true)][string]$Executable,
    [Parameter(Mandatory = $true)][string]$Version,
    [switch]$ValidateOnly
)

$ErrorActionPreference = 'Stop'
[Net.ServicePointManager]::SecurityProtocol = [Net.SecurityProtocolType]::Tls12
$repo = 'top-modem/sms-gateway'
$assetName = 'sms-gateway-x86_64-pc-windows-msvc.exe'
$keyPath = $env:SMS_GATEWAY_UPDATE_SIGNING_KEY
if (-not $keyPath) { $keyPath = Join-Path $env:USERPROFILE '.sms-gateway\signing\update-signing-key.pem' }
if (-not (Test-Path -LiteralPath $keyPath -PathType Leaf)) { throw 'Signing key not found. Configure SMS_GATEWAY_UPDATE_SIGNING_KEY.' }
if ($Version -notmatch '^\d+\.\d+\.\d+$') { throw 'Invalid update version.' }
if ($env:SMS_GATEWAY_UPDATE_PUBLIC_KEY -notmatch '^[0-9a-fA-F]{64}$') { throw 'Update public key is missing or invalid.' }
$executablePath = (Resolve-Path -LiteralPath $Executable).Path
$size = (Get-Item -LiteralPath $executablePath).Length
if ($size -le 0 -or $size -gt 256MB) { throw 'Executable size is outside the update limit.' }

$openssl = Get-Command openssl.exe -ErrorAction SilentlyContinue
if (-not $openssl) {
    $gitOpenSsl = Join-Path $env:ProgramFiles 'Git\usr\bin\openssl.exe'
    if (-not (Test-Path -LiteralPath $gitOpenSsl)) { throw 'OpenSSL is required to sign updates.' }
    $opensslPath = $gitOpenSsl
} else { $opensslPath = $openssl.Source }

$directory = Join-Path ([System.IO.Path]::GetTempPath()) ('sms-gateway-publish-' + [guid]::NewGuid().ToString('N'))
New-Item -ItemType Directory -Path $directory | Out-Null
try {
    $publicDer = Join-Path $directory 'public.der'
    & $opensslPath pkey -in $keyPath -pubout -outform DER -out $publicDer
    if ($LASTEXITCODE -ne 0) { throw 'Cannot read signing key.' }
    $publicBytes = [System.IO.File]::ReadAllBytes($publicDer)
    $prefix = -join ($publicBytes | Select-Object -First 12 | ForEach-Object { $_.ToString('x2') })
    if ($publicBytes.Length -ne 44 -or $prefix -ne '302a300506032b6570032100') { throw 'Signing key is not an Ed25519 key.' }
    $actualKey = -join ($publicBytes[12..43] | ForEach-Object { $_.ToString('x2') })
    if ($actualKey -ne $env:SMS_GATEWAY_UPDATE_PUBLIC_KEY.ToLowerInvariant()) { throw 'Signing key does not match the public key embedded in the build.' }

    $manifestPath = Join-Path $directory 'sms-gateway-windows-update.json'
    $signaturePath = Join-Path $directory 'sms-gateway-windows-update.sig'
    $hash = (Get-FileHash -LiteralPath $executablePath -Algorithm SHA256).Hash.ToLowerInvariant()
    $manifest = [ordered]@{ version = $Version; asset = $assetName; size = $size; sha256 = $hash } | ConvertTo-Json -Compress
    [System.IO.File]::WriteAllText($manifestPath, $manifest, (New-Object System.Text.UTF8Encoding($false)))
    & $opensslPath pkeyutl -sign -rawin -inkey $keyPath -in $manifestPath -out $signaturePath
    if ($LASTEXITCODE -ne 0 -or (Get-Item -LiteralPath $signaturePath).Length -ne 64) { throw 'Failed to sign the update manifest.' }
    & $opensslPath pkeyutl -verify -rawin -pubin -keyform DER -inkey $publicDer -in $manifestPath -sigfile $signaturePath
    if ($LASTEXITCODE -ne 0) { throw 'Update manifest signature verification failed.' }
    if ($ValidateOnly) {
        Write-Host 'Update signing validation succeeded; nothing was published.'
        return
    }

    $credIn = Join-Path $directory 'cred.in'
    $credOut = Join-Path $directory 'cred.out'
    $credErr = Join-Path $directory 'cred.err'
    [System.IO.File]::WriteAllBytes($credIn, [System.Text.Encoding]::ASCII.GetBytes("protocol=https`nhost=github.com`n`n"))
    $proc = Start-Process -FilePath 'git' -ArgumentList 'credential', 'fill' `
        -RedirectStandardInput $credIn -RedirectStandardOutput $credOut -RedirectStandardError $credErr `
        -NoNewWindow -Wait -PassThru
    $credStdout = if (Test-Path -LiteralPath $credOut) { [System.IO.File]::ReadAllText($credOut) } else { '' }
    $credStderr = if (Test-Path -LiteralPath $credErr) { [System.IO.File]::ReadAllText($credErr) } else { '' }
    Remove-Item -LiteralPath $credIn, $credOut, $credErr -Force -ErrorAction SilentlyContinue
    if ($proc.ExitCode -ne 0) {
        if ($credStderr) { Write-Host $credStderr.Trim() }
        throw 'GitHub authentication failed.'
    }
    $username = $null
    $password = $null
    foreach ($line in ($credStdout -split "`r?`n")) {
        if ($line -match '^username=(.*)$') { $username = $Matches[1].Trim() }
        if ($line -match '^password=(.*)$') { $password = $Matches[1].Trim() }
    }
    if (-not $username -or -not $password) { throw 'GitHub credentials are unavailable.' }
    $authorization = [Convert]::ToBase64String([Text.Encoding]::UTF8.GetBytes("${username}:${password}"))
    $headers = @{ Authorization = "Basic $authorization"; 'User-Agent' = 'sms-gateway-local-publisher'; Accept = 'application/vnd.github+json'; 'X-GitHub-Api-Version' = '2022-11-28' }
    $api = "https://api.github.com/repos/$repo/releases"
    $releases = Invoke-RestMethod -Uri "$api`?per_page=100" -Headers $headers -Method Get
    foreach ($releaseItem in $releases) {
        if ($releaseItem.draft -or $releaseItem.prerelease -or $releaseItem.tag_name -notmatch '^portable-v') { continue }
        $previous = $releaseItem.tag_name -replace '^portable-v', ''
        $previousParts = $previous -split '\.'
        $currentParts = $Version -split '\.'
        if ($previousParts.Count -ne 3 -or $previousParts.Where({ $_ -notmatch '^\d+$' }).Count -ne 0) { throw 'Latest release has an incompatible version; publication stopped.' }
        $comparison = 0
        for ($index = 0; $index -lt 3; $index++) {
            $comparison = ([decimal]$currentParts[$index]).CompareTo([decimal]$previousParts[$index])
            if ($comparison -ne 0) { break }
        }
        if ($comparison -le 0) { throw 'Update version is not newer than an existing portable release.' }
    }
    $tag = "portable-v$Version"
    $body = @{ tag_name = $tag; name = "Windows portable $Version"; draft = $true; prerelease = $false } | ConvertTo-Json -Compress
    $release = Invoke-RestMethod -Uri $api -Headers $headers -Method Post -ContentType 'application/json' -Body $body
    $uploadUri = [uri]($release.upload_url -replace '\{.*$', '')
    if ($uploadUri.Scheme -ne 'https' -or $uploadUri.Host -ne 'uploads.github.com') { throw "Unexpected upload URL; draft $tag was not published." }
    foreach ($item in @(
        @{ Name = $assetName; Path = $executablePath },
        @{ Name = 'sms-gateway-windows-update.json'; Path = $manifestPath },
        @{ Name = 'sms-gateway-windows-update.sig'; Path = $signaturePath }
    )) {
        $url = $uploadUri.AbsoluteUri + '?name=' + [uri]::EscapeDataString($item.Name)
        $null = Invoke-RestMethod -Uri $url -Headers $headers -Method Post -ContentType 'application/octet-stream' -InFile $item.Path
    }
    $publishBody = @{ draft = $false; make_latest = 'true' } | ConvertTo-Json -Compress
    $null = Invoke-RestMethod -Uri "$api/$($release.id)" -Headers $headers -Method Patch -ContentType 'application/json' -Body $publishBody
    Write-Host "Published signed Windows update $tag to $repo."
} finally {
    $password = $null
    $authorization = $null
    $headers = $null
    Remove-Item -LiteralPath $directory -Recurse -Force -ErrorAction SilentlyContinue
}