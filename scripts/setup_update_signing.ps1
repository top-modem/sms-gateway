param(
    [string]$KeyDirectory = (Join-Path $env:USERPROFILE '.sms-gateway\signing'),
    [string]$PublicKeyFile = (Join-Path $PSScriptRoot '..\assets\update-public-key.hex')
)

$ErrorActionPreference = 'Stop'
if (Test-Path -LiteralPath $KeyDirectory) { throw 'Signing directory already exists; refusing to replace a key.' }
if (Test-Path -LiteralPath $PublicKeyFile) { throw 'Update public key already exists; refusing to replace it.' }
$openssl = Get-Command openssl.exe -ErrorAction SilentlyContinue
if ($openssl) { $opensslPath = $openssl.Source }
else {
    $opensslPath = Join-Path $env:ProgramFiles 'Git\usr\bin\openssl.exe'
    if (-not (Test-Path -LiteralPath $opensslPath)) { throw 'OpenSSL is required to generate the signing key.' }
}
New-Item -ItemType Directory -Path $KeyDirectory | Out-Null
$identity = [System.Security.Principal.WindowsIdentity]::GetCurrent().User
$acl = New-Object System.Security.AccessControl.DirectorySecurity
$acl.SetAccessRuleProtection($true, $false)
$acl.SetOwner($identity)
$rule = New-Object System.Security.AccessControl.FileSystemAccessRule($identity, 'FullControl', 'ContainerInherit,ObjectInherit', 'None', 'Allow')
$acl.AddAccessRule($rule)
Set-Acl -LiteralPath $KeyDirectory -AclObject $acl
$privateKey = Join-Path $KeyDirectory 'update-signing-key.pem'
$publicDer = Join-Path $KeyDirectory 'public.der'
& $opensslPath genpkey -algorithm ED25519 -out $privateKey
if ($LASTEXITCODE -ne 0) { throw 'Could not generate signing key.' }
& $opensslPath pkey -in $privateKey -pubout -outform DER -out $publicDer
if ($LASTEXITCODE -ne 0) { throw 'Could not derive signing public key.' }
$bytes = [System.IO.File]::ReadAllBytes($publicDer)
if ($bytes.Length -ne 44) { throw 'Unexpected Ed25519 public key format.' }
$publicKey = -join ($bytes[12..43] | ForEach-Object { $_.ToString('x2') })
[System.IO.File]::WriteAllText($PublicKeyFile, $publicKey + "`n", (New-Object System.Text.UTF8Encoding($false)))
Remove-Item -LiteralPath $publicDer -Force
Write-Host "Signing key created in $KeyDirectory. Back it up securely; do not share it."
Write-Host "Public verification key written to $PublicKeyFile."