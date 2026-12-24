# Creates the key that signs Glyph's Linux package repositories. Run it once, on
# your own computer, from the repository's folder:
#
#   powershell -ExecutionPolicy Bypass -File packaging\linux\new-signing-key.ps1
#
# It saves the key in your user folder, stores it on GitHub as the secret
# LINUX_REPO_GPG_KEY, and turns GitHub Pages on for the repository.
# -SkipGitHub only creates the file.
param(
    [string]$Out = (Join-Path $HOME 'glyph-linux-signing-key.asc'),
    [switch]$SkipGitHub
)
$ErrorActionPreference = 'Stop'
$repo = 'TheLunatic1/Glyph'

if (Test-Path -LiteralPath $Out) {
    throw "$Out already exists. A new key would stop updates for everyone who added the old one, so nothing was done."
}
$bash = Join-Path $env:ProgramFiles 'Git\bin\bash.exe'
if (-not (Test-Path -LiteralPath $bash)) { throw 'Git for Windows is needed (it brings gpg).' }
if (-not $SkipGitHub) {
    if (-not (Get-Command gh -ErrorAction SilentlyContinue)) { throw 'The GitHub command line (gh) is needed.' }
    $names = gh secret list --repo $repo --json name --jq '.[].name'
    if ($LASTEXITCODE -ne 0) { throw 'gh cannot read the repository. Run "gh auth login" first.' }
    if ($names -contains 'LINUX_REPO_GPG_KEY') { throw 'GitHub already has the secret LINUX_REPO_GPG_KEY. Nothing was done.' }
}

# The key is made in a temporary folder, not in your own gpg keyring. It has no
# passphrase: the workflow could only use one stored right next to the key.
$env:GLYPH_KEY_OUT = $Out
$script = @'
set -eu
out="$(cygpath -u "$GLYPH_KEY_OUT")"
GNUPGHOME="$(mktemp -d /tmp/gk.XXXXXX)"; export GNUPGHOME
trap 'gpgconf --kill all >/dev/null 2>&1 || true; rm -rf "$GNUPGHOME"' EXIT
gpg --batch --quiet --passphrase '' --quick-gen-key 'Glyph Linux packages' rsa4096 sign never 2>/dev/null
umask 077
gpg --batch --quiet --armor --export-secret-keys > "$out"
printf 'Key fingerprint: '
gpg --batch --with-colons --list-keys 2>/dev/null | awk -F: '$1 == "fpr" { print $10; exit }'
'@
$file = Join-Path $env:TEMP ("glyph-key-" + [guid]::NewGuid().ToString('N') + '.sh')
try {
    [IO.File]::WriteAllText($file, $script.Replace("`r`n", "`n"))
    & $bash $file
    if ($LASTEXITCODE -ne 0) { throw 'Creating the key failed.' }
} finally {
    Remove-Item -LiteralPath $file -ErrorAction SilentlyContinue
    Remove-Item Env:\GLYPH_KEY_OUT -ErrorAction SilentlyContinue
}
if (-not (Select-String -LiteralPath $Out -Pattern 'BEGIN PGP PRIVATE KEY BLOCK' -Quiet)) { throw 'Creating the key failed.' }
Write-Host "Saved the key to $Out"
if ($SkipGitHub) { return }

# cmd's "<" passes the file as it is; PowerShell would change its line ends.
cmd /c "gh secret set LINUX_REPO_GPG_KEY --repo $repo < `"$Out`""
if ($LASTEXITCODE -ne 0) { throw "Storing the secret failed. The key is still in $Out." }

$pages = cmd /c "gh api repos/$repo/pages --jq .build_type 2>nul"
if ($LASTEXITCODE -ne 0) {
    cmd /c "gh api -X POST repos/$repo/pages -f build_type=workflow --silent"
    if ($LASTEXITCODE -ne 0) { throw 'The key is stored, but Pages could not be turned on. On GitHub: Settings > Pages > Source > GitHub Actions.' }
} elseif ($pages -ne 'workflow') {
    throw 'The key is stored, but Pages is used for something else. On GitHub: Settings > Pages > Source > GitHub Actions.'
}
Write-Host ''
Write-Host 'Done. Keep a copy of the key file somewhere safe and private, such as a password manager,'
Write-Host 'and never share it or put it in a repository.'
