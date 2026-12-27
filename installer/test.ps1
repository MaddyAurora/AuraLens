# Installs, updates and removes AuraLens for real. Meant for a throwaway machine (CI).
param([string]$Old, [string]$New, [string]$NewVersion)
$ErrorActionPreference = 'Stop'
if (-not $env:CI) { throw 'This changes the file associations of the current user. Run it on CI only.' }
$Old = (Resolve-Path $Old).Path; $New = (Resolve-Path $New).Path
$script:bad = 0
trap { Write-Host "::error::line $($_.InvocationInfo.ScriptLineNumber): $_"; exit 1 }
function Check($name, $ok, $got = '') {
    if ($ok) { Write-Host "ok    $name" } else { $script:bad++; Write-Host "::error::$name (got: $got)" }
}
Add-Type -ReferencedAssemblies System.Windows.Forms @'
using System; using System.Text; using System.Collections.Generic; using System.Runtime.InteropServices;
public static class T {
  [ComImport, Guid("973810ae-9599-4b88-9e4d-6ee98c9552da"), InterfaceType(ComInterfaceType.InterfaceIsIUnknown)]
  interface IEnum { [PreserveSig] int Next(uint n, out IHandler h, out uint got); }
  [ComImport, Guid("F04061AC-1659-4a3f-A954-775AA57FC083"), InterfaceType(ComInterfaceType.InterfaceIsIUnknown)]
  interface IHandler { void GetName([MarshalAs(UnmanagedType.LPWStr)] out string s); void GetUIName([MarshalAs(UnmanagedType.LPWStr)] out string s); }
  [DllImport("shell32", CharSet=CharSet.Unicode, PreserveSig=false)] static extern void SHAssocEnumHandlers(string ext, int filter, out IEnum e);
  // what "Open with" offers for a type
  public static string[] Handlers(string ext) {
    var r = new List<string>(); IEnum e; SHAssocEnumHandlers(ext, 0, out e); IHandler h; uint n;
    while (e.Next(1, out h, out n) == 0 && n == 1) { string a, b; h.GetName(out a); h.GetUIName(out b); r.Add(b + "|" + a); }
    return r.ToArray(); }
  [DllImport("shlwapi", CharSet=CharSet.Unicode)] static extern int AssocQueryString(int f, int s, string a, string x, StringBuilder o, ref uint n);
  public static string Opens(string ext) { uint n = 1000; var o = new StringBuilder(1000); AssocQueryString(0, 2, ext, null, o, ref n); return o.ToString(); }
  delegate bool CB(IntPtr h, IntPtr l);
  [DllImport("user32")] static extern bool EnumWindows(CB c, IntPtr l);
  [DllImport("user32")] static extern bool EnumChildWindows(IntPtr p, CB c, IntPtr l);
  [DllImport("user32")] static extern bool IsWindowVisible(IntPtr h);
  [DllImport("user32", CharSet=CharSet.Unicode)] static extern int GetWindowText(IntPtr h, StringBuilder s, int n);
  [DllImport("user32", CharSet=CharSet.Unicode)] static extern int GetClassName(IntPtr h, StringBuilder s, int n);
  [DllImport("user32")] public static extern IntPtr SendMessage(IntPtr h, uint m, IntPtr w, IntPtr l);
  [DllImport("user32")] public static extern bool PostMessage(IntPtr h, uint m, IntPtr w, IntPtr l);
  static string Text(IntPtr h) { var s = new StringBuilder(500); GetWindowText(h, s, 500); return s.ToString(); }
  public static IntPtr Window(string title) { IntPtr f = IntPtr.Zero;
    EnumWindows((h, l) => { if (IsWindowVisible(h) && Text(h).StartsWith(title)) { f = h; return false; } return true; }, IntPtr.Zero); return f; }
  public class Ctl { public IntPtr H; public string Text, Class; }
  public static Ctl[] Controls(IntPtr w) { var r = new List<Ctl>();
    EnumChildWindows(w, (h, l) => { if (IsWindowVisible(h)) { var c = new StringBuilder(100); GetClassName(h, c, 100); r.Add(new Ctl { H = h, Text = Text(h), Class = c.ToString() }); } return true; }, IntPtr.Zero);
    return r.ToArray(); }
}
'@
$exe = "$env:LOCALAPPDATA\Programs\AuraLens\AuraLens.exe"
$cls = 'HKCU:\Software\Classes'
$open = "`"$exe`" `"%1`""
function Val($k, $n = '(default)') { (Get-ItemProperty $k -EA SilentlyContinue).$n }
function Msi($a) { $p = Start-Process msiexec -ArgumentList "$a /qn /norestart /l*v target\msi.log" -Wait -PassThru; $p.ExitCode }
function State($when, $version) {
    Check "$when`: exe is $version" ((Get-Item $exe -EA SilentlyContinue).VersionInfo.FileVersion -like "$version*") (Get-Item $exe -EA SilentlyContinue).VersionInfo.FileVersion
    Check "$when`: open command" ((Val "$cls\AuraLens.Image\shell\open\command") -eq $open) (Val "$cls\AuraLens.Image\shell\open\command")
    Check "$when`: by-exe command" ((Val "$cls\Applications\AuraLens.exe\shell\open\command") -eq $open) (Val "$cls\Applications\AuraLens.exe\shell\open\command")
    Check "$when`: registered app" ((Val 'HKCU:\Software\RegisteredApplications' 'AuraLens') -eq 'Software\AuraLens\Capabilities')
    $arp = @(Get-ItemProperty HKCU:\Software\Microsoft\Windows\CurrentVersion\Uninstall\*, HKLM:\Software\Microsoft\Windows\CurrentVersion\Uninstall\*, HKLM:\Software\WOW6432Node\Microsoft\Windows\CurrentVersion\Uninstall\* -EA SilentlyContinue | Where-Object DisplayName -like 'AuraLens*')
    Check "$when`: one entry in installed apps" ($arp.Count -eq 1 -and $arp[0].DisplayVersion -eq $version) ($arp.DisplayVersion -join ', ')
    foreach ($e in '.jpg', '.png', '.webp') {
        $h = @([T]::Handlers($e) | Where-Object { $_ -match 'AuraLens' })
        Check "$when`: one AuraLens in Open with for $e" ($h.Count -eq 1 -and $h[0] -eq "AuraLens|$exe") ($h -join ' ; ')
    }
}
function Buttons($title) { $w = [T]::Window($title); if ($w -ne [IntPtr]::Zero) { [T]::Controls($w) } }
# Clicks through the installer; returns the last page's controls and its Finish button.
function Walk($msi) {
    $script:ui = Start-Process msiexec -ArgumentList "/i `"$msi`" /l*v target\msi-ui.log" -PassThru
    $end = (Get-Date).AddSeconds(60)
    while ((Get-Date) -lt $end) {
        $c = @(Buttons 'AuraLens Setup')
        if ($c | Where-Object { $_.Text -replace '&' -eq 'Finish' }) { return $c }
        $b = $c | Where-Object { ($_.Text -replace '&') -in 'Next', 'Install' } | Select-Object -First 1
        if ($b) { [void][T]::PostMessage($b.H, 0xF5, [IntPtr]::Zero, [IntPtr]::Zero) }
        Start-Sleep -Milliseconds 400
    }
    Check 'installer reaches its last page' $false (($c | ForEach-Object Text) -join ' / ')
}
function Finish($c) {
    if (-not $c) { throw 'the wizard did not get to its last page' }
    $b = $c | Where-Object { $_.Text -replace '&' -eq 'Finish' }
    [void][T]::PostMessage($b.H, 0xF5, [IntPtr]::Zero, [IntPtr]::Zero)
    [void]$script:ui.WaitForExit(20000)
    Start-Sleep 2
    [T]::Window('Make AuraLens the default viewer')
}

# --- an older portable copy registered itself, and is what opens .jpg
$portable = 'C:\Old place\AuraLens.exe'
foreach ($k in 'AuraLens.Image', 'Applications\AuraLens.exe') {
    New-Item "$cls\$k\shell\open\command" -Force -Value "`"$portable`" `"%1`"" | Out-Null
}
Check 'install' (($r = Msi "/i `"$Old`"") -eq 0) $r
State 'install over portable' '0.1.0'
Check 'start menu shortcut' (Test-Path "$env:APPDATA\Microsoft\Windows\Start Menu\Programs\AuraLens.lnk")

# --- the default for a type survives an update, even with the viewer open
$before = [T]::Opens('.jxr')
New-Item "$cls\.auratest" -Force -Value 'AuraLens.Image' | Out-Null
Check 'default before update' ([T]::Opens('.auratest') -eq $exe) ([T]::Opens('.auratest'))
Start-Process $exe; Start-Sleep 3
Check 'viewer runs' ([bool](Get-Process AuraLens -EA SilentlyContinue))
Check 'update while open' (($r = Msi "/i `"$New`"") -eq 0) $r
State 'after update' $NewVersion
Check 'default after update' ([T]::Opens('.auratest') -eq $exe) ([T]::Opens('.auratest'))
Check 'no downgrade' (($r = Msi "/i `"$Old`"") -ne 0) $r
Get-Process AuraLens -EA SilentlyContinue | Stop-Process -Force

# --- uninstall leaves nothing that could offer a missing app
Check 'uninstall' (($r = Msi "/x `"$New`"") -eq 0) $r
Check 'files gone' (-not (Test-Path (Split-Path $exe)))
foreach ($k in "$cls\AuraLens.Image", "$cls\Applications\AuraLens.exe", 'HKCU:\Software\AuraLens') { Check "gone: $k" (-not (Test-Path $k)) }
Check 'not in Open with' (-not ([T]::Handlers('.jpg') -match 'AuraLens'))

# --- the wizard: first install offers the checkbox, and it leads to Windows' choice
$c = Walk $Old
$box = $c | Where-Object { $_.Text -like 'Make AuraLens the default app*' -and $_.Class -eq 'Button' }
Check 'checkbox offered' ([bool]$box) (($c | ForEach-Object Text) -join ' / ')
if ($box) { Check 'checkbox ticked' ([T]::SendMessage($box.H, 0xF0, [IntPtr]::Zero, [IntPtr]::Zero) -eq 1) }
$m = Finish $c
Check 'checkbox starts the default step' ($m -ne [IntPtr]::Zero)
Get-Process AuraLens, SystemSettings -EA SilentlyContinue | Stop-Process -Force

# --- updating while it is the default: says so, asks nothing
# (only imitated: the real choice carries a signature, which the installer does not look at)
function Set-Choice($path) {
    $hkcu = [Microsoft.Win32.Registry]::CurrentUser
    $rights = [Security.AccessControl.RegistryRights]'ReadPermissions, ChangePermissions'
    $k = $hkcu.OpenSubKey($path, [Microsoft.Win32.RegistryKeyPermissionCheck]::ReadWriteSubTree, $rights)
    if ($k) {
        # Windows denies the user writing to an existing choice
        $acl = $k.GetAccessControl()
        foreach ($r in @($acl.Access | Where-Object AccessControlType -eq 'Deny')) { [void]$acl.RemoveAccessRule($r) }
        $k.SetAccessControl($acl); $k.Close()
    }
    $k = $hkcu.CreateSubKey($path); $k.SetValue('ProgId', 'AuraLens.Image'); $k.Close()
}
foreach ($e in 'jpg', 'png') {
    $k = "Software\Microsoft\Windows\CurrentVersion\Explorer\FileExts\.$e"
    Set-Choice "$k\UserChoice"
    if (Test-Path "HKCU:\$k\UserChoiceLatest\ProgId") { Set-Choice "$k\UserChoiceLatest\ProgId" }
}
$c = Walk $New
$t = ($c | ForEach-Object Text) -join ' / '
Check 'update says it stays the default' ($t -like '*stays it after this update*') $t
Check 'no checkbox then' (-not ($c | Where-Object { $_.Text -like 'Make AuraLens the default app*' })) $t
$m = Finish $c
Check 'and asks nothing' ($m -eq [IntPtr]::Zero)
State 'after wizard update' $NewVersion
if ($script:bad) { throw "$script:bad installer checks failed" }
Write-Host 'All installer checks passed'
