# Runs as an administrator, with $Exe (this program), $Sid (the person it is for) and $Remove set above.
$ErrorActionPreference = 'Stop'
# Started from PowerShell 7, this one would look for its modules in the wrong place.
$env:PSModulePath = [Environment]::GetEnvironmentVariable('PSModulePath', 'Machine')
# It runs without a window, since a click in a console window would pause it.
function Show-Message($text, $icon) { $null = (New-Object -ComObject WScript.Shell).Popup($text, 0, 'reach', $icon) }
$dir = "$env:ProgramFiles\reach"
$target = "$dir\reach.exe"
$data = "$env:ProgramData\reach"
try {
    # Disabled first, or the repeating trigger could start it again.
    $tasks = Get-ScheduledTask -TaskPath '\reach\' -ErrorAction Ignore
    if ($tasks) { $null = $tasks | Disable-ScheduledTask }
    # Not with Stop-ScheduledTask, which returns while the old program still holds its port.
    Get-CimInstance Win32_Process -Filter "Name = 'reach.exe'" |
        Where-Object { $_.ExecutablePath -eq $target -and $_.CommandLine -like '* serve' } |
        ForEach-Object { Stop-Process -Id $_.ProcessId -Force -PassThru } | Wait-Process

    if ($Remove) {
        $null = netsh advfirewall firewall delete rule name=reach dir=in program="$target"
        if (Test-Path $target) {
            & $target --system release-cable
            if ($LASTEXITCODE) { Show-Message 'The Mac''s USB port could not be given back: uninstall it in Device Manager and replug the Mac.' 48 }
        }
        if ($tasks) { $tasks | Unregister-ScheduledTask -Confirm:$false }
    } else {
        $null = New-Item -ItemType Directory -Force $dir
        if ($Exe -ne $target) {
            Copy-Item -LiteralPath $Exe "$dir\reach.new.exe" -Force
            Remove-Item "$dir\reach.old*.exe" -Force -ErrorAction SilentlyContinue
            # A running program can be renamed but not replaced.
            if (Test-Path $target) { Move-Item $target "$dir\reach.old$PID.exe" }
            Move-Item "$dir\reach.new.exe" $target
        }

        # Anyone may create folders in ProgramData, so one that is already there must belong to an administrator.
        $rules = New-Object Security.AccessControl.DirectorySecurity
        $rules.SetSecurityDescriptorSddlForm('O:BAG:SYD:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)')
        $null = [IO.Directory]::CreateDirectory($data, $rules)
        $owner = (Get-Acl $data).GetOwner([Security.Principal.SecurityIdentifier]).Value
        if ($owner -notin 'S-1-5-18', 'S-1-5-32-544' -or ((Get-Item $data -Force).Attributes -band [IO.FileAttributes]::ReparsePoint)) {
            throw "$data belongs to someone else. Look at it, remove it, and install again."
        }

        # Every network, since Windows calls a cable to a Mac public. Strangers are refused by their key.
        $null = netsh advfirewall firewall delete rule name=reach dir=in program="$target"
        $null = netsh advfirewall firewall add rule name=reach dir=in action=allow protocol=tcp profile=any program="$target"
        if ($LASTEXITCODE) { throw 'The firewall rule could not be added.' }

        function Add-Task($name, $trigger, $principal, $arguments) {
            # The repetition is the watchdog: it starts reach again within a minute if it ever stops.
            $null = Register-ScheduledTask -TaskPath '\reach\' -TaskName $name -Force -Xml @"
<Task version="1.3" xmlns="http://schemas.microsoft.com/windows/2004/02/mit/task">
  <Triggers>$trigger</Triggers>
  <Principals><Principal id="Author">$principal</Principal></Principals>
  <Settings>
    <MultipleInstancesPolicy>IgnoreNew</MultipleInstancesPolicy>
    <DisallowStartIfOnBatteries>false</DisallowStartIfOnBatteries>
    <StopIfGoingOnBatteries>false</StopIfGoingOnBatteries>
    <IdleSettings><StopOnIdleEnd>false</StopOnIdleEnd><RestartOnIdle>false</RestartOnIdle></IdleSettings>
    <ExecutionTimeLimit>PT0S</ExecutionTimeLimit>
    <Priority>5</Priority>
  </Settings>
  <Actions Context="Author"><Exec><Command>$target</Command><Arguments>$arguments</Arguments></Exec></Actions>
</Task>
"@
            Start-ScheduledTask -TaskPath '\reach\' -TaskName $name
        }
        $repeat = '<Repetition><Interval>PT1M</Interval></Repetition>'
        $now = "<RegistrationTrigger>$repeat</RegistrationTrigger>"
        Add-Task system "<BootTrigger>$repeat</BootTrigger>$now" `
            '<UserId>S-1-5-18</UserId><RunLevel>HighestAvailable</RunLevel>' '--system serve'
        Add-Task user "<LogonTrigger>$repeat<UserId>$Sid</UserId></LogonTrigger>$now" `
            "<UserId>$Sid</UserId><LogonType>InteractiveToken</LogonType><RunLevel>LeastPrivilege</RunLevel>" serve
    }

    # Read and written unexpanded, so that entries such as %SystemRoot% stay as they are.
    $key = [Microsoft.Win32.Registry]::LocalMachine.OpenSubKey('SYSTEM\CurrentControlSet\Control\Session Manager\Environment', $true)
    $path = $key.GetValue('Path', '', 'DoNotExpandEnvironmentNames')
    $there = ($path -split ';').TrimEnd('\') -contains $dir
    if ($there -eq [bool]$Remove) {
        $new = if ($Remove) { ($path -split ';' | Where-Object { $_.TrimEnd('\') -ne $dir }) -join ';' } else { $path.TrimEnd(';') + ";$dir" }
        $key.SetValue('Path', $new, 'ExpandString')
        # Any change through this call tells open programs to read the settings again.
        [Environment]::SetEnvironmentVariable('REACH_REFRESH', $null, 'Machine')
    }

    if ($Remove) {
        for ($i = 0; (Test-Path $dir) -and $i -lt 20; $i++) {
            Remove-Item $dir -Recurse -Force -ErrorAction SilentlyContinue
            Start-Sleep -Milliseconds 300
        }
        if (Test-Path $dir) { throw "$dir is still in use. Close what uses it and delete it." }
        Show-Message "reach is removed. Its keys and settings are still in $data and in each person's AppData\Local\reach." 64
    }
} catch {
    # A failed update must not leave the installed one switched off.
    if ($tasks -and -not $Remove) { $tasks | Enable-ScheduledTask -ErrorAction Ignore | Start-ScheduledTask -ErrorAction Ignore }
    Show-Message "$_" 16
    exit 1
}
