# Resolve a single installed tool by exact literal path, never by a PATH search.
function Resolve-NativeToolPath {
    param(
        [Parameter(Mandatory=$true)][string]$Root,
        [Parameter(Mandatory=$true)][string]$Relative
    )
    if (-not [IO.Path]::IsPathFullyQualified($Root)) {
        throw 'Native tool root must be absolute'
    }
    $item = Get-Item -LiteralPath (Join-Path $Root $Relative) -ErrorAction Stop
    if ($item -isnot [IO.FileInfo]) { throw "Native tool is not a file: $Relative" }
    return [string]$item.FullName
}
