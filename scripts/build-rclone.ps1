# Builds rclone with Google Drive as its only cloud into vendor\. Needs Go 1.21 or later, which
# gets the exact version named in go.mod by itself; go.sum pins the source of everything.
$ErrorActionPreference = 'Stop'
$root = Split-Path $PSScriptRoot
$env:CGO_ENABLED = '0'
$env:GOOS = 'windows'
$env:GOARCH = 'amd64'
Push-Location "$root\rclone-drive"
try {
    $version = go list -m -f '{{.Version}}' github.com/rclone/rclone
    if ($LASTEXITCODE) { throw 'go list failed' }
    go build -trimpath -tags cmount -o "$root\vendor\rclone.exe" `
        -ldflags "-s -w -X github.com/rclone/rclone/fs.Version=$version-drive" .
    if ($LASTEXITCODE) { throw 'go build failed' }
    Write-Output "rclone $version-drive is in $root\vendor"
} finally {
    Pop-Location
}
