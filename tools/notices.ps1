<#
Writes the licence notices of everything compiled into Storely (run by build.ps1).
  pwsh -File tools\notices.ps1 -Target x86_64-pc-windows-msvc -Out dist\Storely\THIRD-PARTY-NOTICES.txt
Fails when a library has a licence that isn't on the list below, so a new one is always looked at first.
#>
param([Parameter(Mandatory)][string]$Target, [Parameter(Mandatory)][string]$Out)
$ErrorActionPreference = 'Stop'

$known = '0BSD', 'Apache-2.0', 'BSD-2-Clause', 'BSD-3-Clause', 'BSL-1.0', 'CC0-1.0', 'CDLA-Permissive-2.0', 'ISC', 'MIT',
    'MIT-0', 'Unicode-3.0', 'Unlicense', 'Zlib', 'LicenseRef-Slint-Royalty-free-2.0'
# offered as alternatives only; Storely uses Slint under its royalty-free licence
$notUsed = 'GPL-3.0-only', 'LicenseRef-Slint-Software-3.0'

$meta = cargo metadata --locked --format-version 1 --filter-platform $Target | ConvertFrom-Json -AsHashtable
if ($LASTEXITCODE) { throw 'cargo metadata failed' }
$tree = cargo tree --locked --target $Target -e normal,no-proc-macro --prefix none -f '{p}'
if ($LASTEXITCODE) { throw 'cargo tree failed' }
$packages = @{}
foreach ($p in $meta.packages) { $packages["$($p.name) $($p.version)"] = $p }
$ship = $tree | ForEach-Object { $w = $_ -split ' '; "$($w[0]) $($w[1].TrimStart('v'))" } | Sort-Object -Unique |
    Where-Object { $_ -notmatch '^storely ' }

$list = @(); $texts = [ordered]@{}; $noFile = @()
function Add-Text([string]$text, [string]$who) {
    $text = ($text -replace "`r`n", "`n").Trim()
    $key = $text -replace '\s+', ' '
    if (-not $texts.Contains($key)) { $texts[$key] = @{ Text = $text; For = [Collections.Generic.List[string]]::new() } }
    if ($who -notin $texts[$key].For) { $texts[$key].For.Add($who) }
}

$apache = $boost = $null
foreach ($s in $ship) {
    $p = $packages[$s]
    if (-not $p) { throw "no details for $s" }
    $ids = [regex]::Matches("$($p.license)", '[A-Za-z0-9][\w.\-]*') | ForEach-Object Value | Where-Object { $_ -notin 'OR', 'AND', 'WITH' }
    if (-not $ids) { throw "$s has no licence" }
    foreach ($id in $ids) { if ($id -notin $known + $notUsed) { throw "$s has a licence nobody has looked at: $($p.license)" } }
    if (-not ($ids | Where-Object { $_ -in $known })) { throw "$s can't be shipped under $($p.license)" }
    $list += "$s  |  $($p.license)  |  $($p.repository)"
    $dir = Split-Path $p.manifest_path
    $files = @(Get-ChildItem $dir -File | Where-Object Name -match '^(LICEN[CS]E|COPYING|NOTICE|UNLICENSE|COPYRIGHT)')
    if (Test-Path "$dir\LICENSES") { $files += Get-ChildItem "$dir\LICENSES" -File }
    $files = @($files | Where-Object Name -notmatch 'GPL|Slint-Software')
    foreach ($f in $files) {
        $t = Get-Content $f.FullName -Raw
        Add-Text $t $s
        if (-not $apache -and $t -match 'Apache License\s+Version 2\.0' -and $t -match 'END OF TERMS') { $apache = $t }
        if (-not $boost -and $t -match '^\s*Boost Software License') { $boost = $t }
    }
    if (-not $files) { $noFile += , @($s, $ids, $p) }
}

$mit = @"
MIT License

{0}

Permission is hereby granted, free of charge, to any person obtaining a copy of this software and associated documentation files (the "Software"), to deal in the Software without restriction, including without limitation the rights to use, copy, modify, merge, publish, distribute, sublicense, and/or sell copies of the Software, and to permit persons to whom the Software is furnished to do so, subject to the following conditions:

The above copyright notice and this permission notice shall be included in all copies or substantial portions of the Software.

THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY, FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM, OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE SOFTWARE.
"@
# these don't put a licence file in their package: the standard text, with the authors they name
foreach ($n in $noFile) {
    $s, $ids, $p = $n
    $who = ($p.authors | ForEach-Object { $_ -replace '\s*<[^>]*>', '' }) -join ', '
    if (-not $who) { $who = "The $($p.name) authors" }
    if ('MIT' -in $ids) { Add-Text ($mit -f "Copyright (c) $who") $s }
    elseif ('Apache-2.0' -in $ids -and $apache) { Add-Text $apache $s }
    elseif ('BSL-1.0' -in $ids -and $boost) { Add-Text $boost $s }
    else { throw "$s has no licence file and no standard text here ($($p.license))" }
}

$std = Join-Path (rustc --print sysroot) 'share\doc\rust\COPYRIGHT-library.html'
if (-not (Test-Path $std)) { throw "missing $std" }
$html = (Get-Content $std -Raw) -replace '(?s)<(style|script|head)\b.*?</\1>', '' -replace '<[^>]+>', ''
$rust = ([Net.WebUtility]::HtmlDecode($html) -replace "`r`n", "`n" -replace '[ \t]+\n', "`n" -replace '\n{3,}', "`n`n").Trim()

$line = '=' * 100
$compiler = (rustc --version) -replace '\s*\(.*', ''
$parts = @(
    'Storely is made with the open-source software below. Thank you to everyone who wrote it.', ''
    'Storely itself is under the MIT licence (see LICENSE). Slint is used under the Slint Royalty-free Licence 2.0.', ''
    ('{0} libraries, and {1} with its standard library' -f $list.Count, $compiler), $line
)
$parts += $list
foreach ($t in $texts.Values) {
    $names = $t['For'] -join ', '
    $parts += '', $line, "For: $names", $line, '', $t['Text']
}
$parts += '', $line, 'The Rust standard library', $line, '', $rust, ''
$all = $parts -join "`n"
[IO.File]::WriteAllText([IO.Path]::GetFullPath($Out, $PWD.Path), ($all -replace "`r?`n", "`r`n"))
Write-Host "notices: $($list.Count) libraries, $($texts.Count) licence texts, $($noFile.Count) from standard text"
