# Install the native aiup binary for the current Windows user.

& {
    $ErrorActionPreference = 'Stop'
    $ProgressPreference = 'SilentlyContinue'

    if ($args.Count -ne 0) { throw 'This installer takes no arguments.' }
    if ($PSVersionTable.PSVersion.Major -ge 6 -and -not $IsWindows) {
        throw 'This installer is for Windows.'
    }
    if (-not $env:LOCALAPPDATA -or -not [IO.Path]::IsPathRooted($env:LOCALAPPDATA)) {
        throw 'LOCALAPPDATA must be set to an absolute path.'
    }

    $base = $env:AIUP_RELEASE_BASE
    if (-not $base) { $base = 'https://github.com/travisjneuman/aiup/releases/latest/download' }
    $base = $base.TrimEnd('/')
    $archiveName = 'aiup-x86_64-pc-windows-msvc.zip'
    $bin = Join-Path $env:LOCALAPPDATA 'Programs\aiup\bin'
    $exe = Join-Path $bin 'aiup.exe'
    $old = Join-Path $bin 'aiup.exe.old'
    $id = [Guid]::NewGuid().ToString('N')
    $stage = Join-Path $env:LOCALAPPDATA ('Temp\aiup-install-' + $id)
    $sums = Join-Path $stage 'SHA256SUMS'
    $archive = Join-Path $stage $archiveName
    $incoming = Join-Path $bin ('.aiup-install-' + $id + '.exe')

    Add-Type -AssemblyName System.Net.Http
    if ($PSVersionTable.PSVersion.Major -ge 6) {
        Add-Type -AssemblyName System.IO.Compression.ZipFile
    } else {
        Add-Type -AssemblyName System.IO.Compression.FileSystem
    }

    function Save-ReleaseAsset([string]$Name, [string]$Destination) {
        $uri = [Uri]("$base/$Name")
        for ($redirects = 0; $redirects -le 10; $redirects++) {
            if (-not $uri.IsAbsoluteUri -or $uri.Scheme -ne 'https') {
                throw 'Release downloads require HTTPS.'
            }
            $response = $client.GetAsync($uri, [Net.Http.HttpCompletionOption]::ResponseHeadersRead).GetAwaiter().GetResult()
            try {
                if ([int]$response.StatusCode -in @(301, 302, 303, 307, 308) -and $response.Headers.Location) {
                    $uri = [Uri]::new($uri, $response.Headers.Location)
                    continue
                }
                [void]$response.EnsureSuccessStatusCode()
                $file = [IO.File]::Open($Destination, [IO.FileMode]::CreateNew)
                try {
                    [void]$response.Content.CopyToAsync($file).GetAwaiter().GetResult()
                } finally {
                    $file.Dispose()
                }
                return
            } finally {
                $response.Dispose()
            }
        }
        throw "Too many redirects while downloading $Name."
    }

    $previousProtocol = [Net.ServicePointManager]::SecurityProtocol
    $handler = $null
    $client = $null
    try {
        [Net.ServicePointManager]::SecurityProtocol = [Net.SecurityProtocolType]::Tls12
        $handler = [Net.Http.HttpClientHandler]::new()
        $handler.AllowAutoRedirect = $false
        if ($PSVersionTable.PSVersion.Major -ge 6) {
            $handler.SslProtocols = [Security.Authentication.SslProtocols]::Tls12
        }
        $client = [Net.Http.HttpClient]::new($handler)

        # The staging folder inherits the current user's profile permissions.
        [void][IO.Directory]::CreateDirectory($stage)
        Save-ReleaseAsset 'SHA256SUMS' $sums
        Save-ReleaseAsset $archiveName $archive

        $checksumPattern = '^(\S+)[ \t]+\*?' + [regex]::Escape($archiveName) + '[ \t]*$'
        $hashes = @(foreach ($line in [IO.File]::ReadLines($sums)) {
            if ($line -cmatch $checksumPattern) { $Matches[1] }
        })
        if ($hashes.Count -ne 1 -or $hashes[0] -notmatch '^[0-9a-fA-F]{64}$') {
            throw "SHA256SUMS must contain one valid checksum for $archiveName."
        }
        if ((Get-FileHash -LiteralPath $archive -Algorithm SHA256).Hash -ne $hashes[0]) {
            throw "SHA-256 mismatch for $archiveName."
        }

        [void][IO.Directory]::CreateDirectory($bin)
        $zip = [IO.Compression.ZipFile]::OpenRead($archive)
        try {
            $entries = @($zip.Entries | Where-Object { $_.FullName -ceq 'aiup.exe' })
            if ($entries.Count -ne 1 -or $entries[0].Length -eq 0) {
                throw "$archiveName must contain one nonempty aiup.exe."
            }
            [IO.Compression.ZipFileExtensions]::ExtractToFile($entries[0], $incoming)
        } finally {
            $zip.Dispose()
        }

        $movedPrevious = $false
        if ([IO.File]::Exists($exe)) {
            # Windows can rename a running executable. Keep it until the new one is in place.
            try {
                [IO.File]::Delete($old)
                [IO.File]::Move($exe, $old)
                $movedPrevious = $true
            } catch {
                throw "Could not move the previous aiup.exe. Close running aiup processes and try again. $($_.Exception.Message)"
            }
        }
        try {
            [IO.File]::Move($incoming, $exe)
        } catch {
            if ($movedPrevious -and -not [IO.File]::Exists($exe)) {
                try {
                    [IO.File]::Move($old, $exe)
                } catch {
                    throw "Could not restore the previous executable from $old. $($_.Exception.Message)"
                }
            }
            throw
        }

        try {
            [IO.File]::Delete($old)
        } catch {
            Write-Warning 'Close older aiup processes to let aiup remove aiup.exe.old on a later run.'
        }

        foreach ($name in @('aiup.ps1', 'aiup.cmd', 'aiup')) {
            $shim = Join-Path $bin $name
            if (Test-Path -LiteralPath $shim -PathType Leaf) {
                Remove-Item -LiteralPath $shim -Force
            }
        }

        Write-Host "Installed aiup in $bin"
        & $exe version
        if ($LASTEXITCODE -ne 0) { throw "aiup version exited with code $LASTEXITCODE." }

        if ($env:AIUP_NO_MODIFY_PATH -ne '1') {
            & $exe setup-path $bin
            if ($LASTEXITCODE -ne 0) { throw "aiup setup-path exited with code $LASTEXITCODE." }
            if (($env:Path -split ';') -notcontains $bin) {
                if ($env:Path) { $env:Path = "$bin;$env:Path" }
                else { $env:Path = $bin }
            }
        }
    } finally {
        if ($null -ne $client) { $client.Dispose() }
        elseif ($null -ne $handler) { $handler.Dispose() }
        [Net.ServicePointManager]::SecurityProtocol = $previousProtocol
        Remove-Item -LiteralPath $incoming -Force -ErrorAction SilentlyContinue
        Remove-Item -LiteralPath $stage -Recurse -Force -ErrorAction SilentlyContinue
    }
} @args
