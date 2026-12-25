# Checks the shared popup stack (docs/popup-stack.md) with two programs: our window without a video
# (screen/examples/stack-window.rs) and a stand-in for Porchlight (screen/examples/stack-peer.rs).
#   cargo build -p tapline-screen --example stack-window --example stack-peer
#   pwsh tools/popup-stack-check.ps1 [-Only name]
# It moves the mouse for the drags: leave the PC alone meanwhile. Much of it comes from Porchlight's
# tools/popup-stack-check.ps1 (MIT License, Copyright (c) 2026 Porchlight contributors).
# With -App (a test build of Tapline.exe, see docs/VIDEO.md) also its mini player; its settings are in a new
# folder of their own meanwhile, and the build has to be one with TAPLINE_TEST_PRODUCT.
param([string]$Only, [string]$Folder, [string]$App, [string]$Product = "TaplineVideoTest")
$ErrorActionPreference = "Stop"
if (-not $Folder) { $Folder = Join-Path (Resolve-Path (Join-Path $PSScriptRoot "..")) "target\debug\examples" }
$Exe = Join-Path $Folder "stack-window.exe"
$Peer = Join-Path $Folder "stack-peer.exe"

Add-Type -TypeDefinition @'
using System; using System.Collections.Generic; using System.Linq; using System.Runtime.InteropServices; using System.Text;
public class Win { public long H; public int Pid; public string Cls, Title; public int X, Y, W, Ht; public ulong Ver, Order, Corner, Mon, Size;
  public string Rect { get { return X + "," + Y + "," + W + "," + Ht; } } }
public static class T {
  [StructLayout(LayoutKind.Sequential)] public struct RECT { public int L, T, R, B; }
  [StructLayout(LayoutKind.Sequential)] public struct POINT { public int X, Y; }
  [StructLayout(LayoutKind.Sequential)] public struct MI { public int cb; public RECT mon, work; public int flags; }
  [StructLayout(LayoutKind.Sequential)] public struct ABD { public int cb; public IntPtr h; public uint msg, edge; public RECT rc; public IntPtr lp; }
  delegate bool EP(IntPtr h, IntPtr l);
  [DllImport("user32")] static extern bool EnumWindows(EP p, IntPtr l);
  [DllImport("user32")] public static extern bool IsWindowVisible(IntPtr h);
  [DllImport("user32", CharSet=CharSet.Unicode)] static extern IntPtr GetProp(IntPtr h, string n);
  [DllImport("user32")] static extern uint GetWindowThreadProcessId(IntPtr h, out int pid);
  [DllImport("user32", CharSet=CharSet.Unicode)] static extern int GetClassName(IntPtr h, StringBuilder s, int n);
  [DllImport("user32", CharSet=CharSet.Unicode)] static extern int GetWindowText(IntPtr h, StringBuilder s, int n);
  [DllImport("user32")] static extern bool GetWindowRect(IntPtr h, out RECT r);
  [DllImport("user32")] public static extern bool SetCursorPos(int x, int y);
  [DllImport("user32")] public static extern bool GetCursorPos(out POINT p);
  [DllImport("user32")] static extern IntPtr WindowFromPoint(POINT p);
  [DllImport("user32")] static extern IntPtr GetAncestor(IntPtr h, uint f);
  [DllImport("user32")] public static extern void mouse_event(uint f, int x, int y, uint d, IntPtr e);
  [DllImport("user32")] public static extern bool PostMessage(IntPtr h, uint m, IntPtr w, IntPtr l);
  [DllImport("user32")] static extern bool GetMonitorInfo(IntPtr m, ref MI i);
  [DllImport("user32")] static extern IntPtr MonitorFromPoint(POINT p, uint f);
  [DllImport("shcore")] static extern int GetDpiForMonitor(IntPtr m, int t, out uint x, out uint y);
  [DllImport("user32")] public static extern IntPtr SetThreadDpiAwarenessContext(IntPtr c);
  [DllImport("shell32")] static extern IntPtr SHAppBarMessage(uint m, ref ABD d);
  [DllImport("user32", CharSet=CharSet.Unicode)] static extern IntPtr CreateWindowEx(uint ex, string c, string t, uint s, int x, int y, int w, int h, IntPtr p, IntPtr m, IntPtr i, IntPtr l);
  [DllImport("user32")] static extern bool DestroyWindow(IntPtr h);
  public static List<Win> All() {
    var o = new List<Win>();
    EnumWindows((h, l) => { if (!IsWindowVisible(h)) return true;
      var w = new Win { H = (long)h, Ver = (ulong)(long)GetProp(h, "PopupStack.Version"), Order = (ulong)(long)GetProp(h, "PopupStack.Order"), Corner = (ulong)(long)GetProp(h, "PopupStack.Corner"), Mon = (ulong)(long)GetProp(h, "PopupStack.Monitor"), Size = (ulong)(long)GetProp(h, "PopupStack.Size") };
      GetWindowThreadProcessId(h, out w.Pid); var s = new StringBuilder(99); GetClassName(h, s, 99); w.Cls = s.ToString();
      s.Clear(); GetWindowText(h, s, 99); w.Title = s.ToString();
      RECT r; GetWindowRect(h, out r); w.X = r.L; w.Y = r.T; w.W = r.R - r.L; w.Ht = r.B - r.T; o.Add(w); return true; }, IntPtr.Zero);
    return o; }
  public static MI Mon(out int dpi) { var m = MonitorFromPoint(new POINT(), 1); var i = new MI { cb = 40 }; GetMonitorInfo(m, ref i); uint x, y; GetDpiForMonitor(m, 0, out x, out y); dpi = (int)x; return i; }
  // the layout once more, from the rules
  public static List<string> Layout(int corner, int gap, List<int[]> sizes) {
    int dpi; var k = Mon(out dpi).work; int iw = k.R - k.L - 2 * gap, ih = k.B - k.T - 2 * gap, col = 0, wide = 0, y = 0; var o = new List<string>();
    foreach (var z in sizes) { int w = Math.Min(z[0], iw), h = Math.Min(z[1], ih);
      if (y > 0 && y + h > ih) { col += wide + gap; wide = 0; y = 0; }
      if (col + w > iw) col = 0;
      int px = corner == 2 || corner == 4 ? k.R - gap - col - w : k.L + gap + col, py = corner >= 3 ? k.B - gap - y - h : k.T + gap + y;
      o.Add(px + "," + py + "," + w + "," + h); y += h + gap; wide = Math.Max(wide, w); }
    return o; }
  // "" when every stacked window of these programs is at its place; skip: dragged or full screen
  public static string Check(int[] pids, long skip) {
    int dpi; var mi = Mon(out dpi); ulong mon = ((ulong)((uint)mi.mon.L ^ 0x80000000u) << 32) | ((uint)mi.mon.T ^ 0x80000000u);
    var all = All(); var bad = new StringBuilder();
    foreach (var w in all.Where(w => pids.Contains(w.Pid) && w.Ver != 0 && (w.Order == 0 || w.Corner < 1 || w.Corner > 4 || w.Mon != mon || w.Size == 0))) bad.Append("odd values on " + w.H + "; ");
    foreach (var g in all.Where(w => w.Ver != 0 && w.Mon == mon).GroupBy(w => w.Corner)) {
      var s = g.OrderBy(w => w.Order).ThenBy(w => (ulong)w.H).ToList();
      var want = Layout((int)g.Key, 12 * dpi / 96, s.Select(w => new[] { (int)(w.Size >> 32), (int)(w.Size & 0xffffffff) }).ToList());
      for (int i = 0; i < s.Count; i++) if (s[i].H != skip && s[i].Rect != want[i]) bad.Append("corner " + g.Key + " place " + i + ": " + s[i].Rect + " not " + want[i] + "; "); }
    return bad.ToString(); }
  [DllImport("user32", CharSet=CharSet.Unicode)] static extern bool SetProp(IntPtr h, string n, IntPtr v);
  [DllImport("user32", CharSet=CharSet.Unicode)] static extern IntPtr RemoveProp(IntPtr h, string n);
  static IntPtr odd;
  // a window of somebody who gets the values wrong; without values it goes
  public static void Odd(params ulong[] v) {
    if (odd != IntPtr.Zero) { DestroyWindow(odd); odd = IntPtr.Zero; }
    if (v.Length == 0) return;
    odd = CreateWindowEx(0x08000080, "Static", "", 0x90000000, 40, 40, 90, 60, IntPtr.Zero, IntPtr.Zero, IntPtr.Zero, IntPtr.Zero);
    var n = new[] { "Order", "Corner", "Monitor", "Size", "Version" };
    for (int i = 0; i < 5; i++) if (v[i] != 0) SetProp(odd, "PopupStack." + n[i], (IntPtr)unchecked((long)v[i])); }
  [StructLayout(LayoutKind.Sequential)] struct GTI { public int cb, flags; public IntPtr active, focus, capture, menu, move, caret; public RECT rc; }
  [DllImport("user32")] static extern bool GetGUIThreadInfo(uint t, ref GTI i);
  // whether Windows moves the window now, or changes its size
  public static bool Dragging(long h) { int p; var i = new GTI { cb = Marshal.SizeOf(typeof(GTI)) }; return GetGUIThreadInfo(GetWindowThreadProcessId((IntPtr)h, out p), ref i) && (i.flags & 2) != 0; }
  [DllImport("user32")] static extern IntPtr GetForegroundWindow();
  public static int InFront() { int p; GetWindowThreadProcessId(GetForegroundWindow(), out p); return p; }
  // whether the window has the mouse: ours take it when a press arrives
  public static bool HasMouse(long h) { int p; var i = new GTI { cb = Marshal.SizeOf(typeof(GTI)) }; return GetGUIThreadInfo(GetWindowThreadProcessId((IntPtr)h, out p), ref i) && (long)i.capture == h; }
  [DllImport("user32")] static extern void keybd_event(byte vk, byte scan, uint f, IntPtr e);
  public static void Type(byte vk) { keybd_event(vk, 0, 1, IntPtr.Zero); keybd_event(vk, 0, 3, IntPtr.Zero); }
  public static void AltTab() { keybd_event(0x12, 0, 0, IntPtr.Zero); keybd_event(9, 0, 0, IntPtr.Zero); keybd_event(9, 0, 2, IntPtr.Zero); keybd_event(0x12, 0, 2, IntPtr.Zero); }
  [DllImport("user32")] static extern IntPtr GetWindowLongPtr(IntPtr h, int i);
  public static bool OnTop(long h) { return ((long)GetWindowLongPtr((IntPtr)h, -20) & 8) != 0; }
  [DllImport("user32")] static extern bool SetWindowPos(IntPtr h, IntPtr a, int x, int y, int w, int ht, uint f);
  public static void Resize(long h, int w, int ht) { SetWindowPos((IntPtr)h, IntPtr.Zero, 0, 0, w, ht, 0x16); }
  public static bool Over(long h, int x, int y) { return (long)GetAncestor(WindowFromPoint(new POINT { X = x, Y = y }), 2) == h; }
  public static string ClassAt(int x, int y) { var s = new StringBuilder(99); GetClassName(GetAncestor(WindowFromPoint(new POINT { X = x, Y = y }), 2), s, 99); return s.ToString(); }
  static IntPtr bar;
  // reserves `px` at the bottom above the taskbar, as an app bar does, and gives it back with 0
  public static void Reserve(int px) {
    var d = new ABD { cb = Marshal.SizeOf(typeof(ABD)) };
    if (px == 0) { if (bar != IntPtr.Zero) { d.h = bar; SHAppBarMessage(1, ref d); DestroyWindow(bar); bar = IntPtr.Zero; } return; }
    int dpi; var k = Mon(out dpi).work;
    bar = CreateWindowEx(0x08000080, "Static", "", 0x80000000, k.L, k.B - px, k.R - k.L, px, IntPtr.Zero, IntPtr.Zero, IntPtr.Zero, IntPtr.Zero);
    d.h = bar; d.msg = 0x8001; SHAppBarMessage(0, ref d); d.edge = 3; d.rc = new RECT { L = k.L, R = k.R, T = k.B - px, B = k.B }; SHAppBarMessage(3, ref d); }
}
'@
[void][T]::SetThreadDpiAwarenessContext([IntPtr]-4)

$script:results = @(); $script:ours = $null; $script:peerp = $null; $script:fails = @(); $script:h = 0; $script:player = $null; $script:data = $null
function Start-Program([string]$exe) {
    $i = [Diagnostics.ProcessStartInfo]::new($exe); $i.UseShellExecute = $false; $i.RedirectStandardInput = $true; $i.RedirectStandardOutput = $true
    $i.CreateNoWindow = $true
    [Diagnostics.Process]::Start($i)
}
function Start-Ours { $script:ours = Start-Program $Exe; $script:h = [long]$script:ours.StandardOutput.ReadLine() }
function Start-Peer { $script:peerp = Start-Program $Peer; Start-Sleep -Milliseconds 400 }
function Start-Both { Start-Ours; Start-Peer }
function Stop-Both {
    foreach ($p in $script:ours, $script:peerp, $script:player) { if ($p -and -not $p.HasExited) { $p.Kill(); [void]$p.WaitForExit(5000) } }
    $script:ours = $null; $script:peerp = $null; $script:player = $null
}
function Ask($p, [string]$c) { $p.StandardInput.WriteLine($c); $p.StandardInput.Flush(); $p.StandardOutput.ReadLine() }
function Ours([string]$c) { [void](Ask $script:ours $c) }
function Peer([string]$c) { Ask $script:peerp $c }
function Pids { @($script:ours, $script:peerp, $script:player | Where-Object { $_ } | ForEach-Object Id) }
function Win([long]$h) { [T]::All() | Where-Object H -eq $h }
function Open-Peer([int]$w = 480, [int]$h = 270) { $a = (Peer "open $w $h") -split " "; [pscustomobject]@{ N = [int]$a[0]; H = [long]$a[1] } }
function Wait-For([scriptblock]$b, [double]$s) { $t = [Diagnostics.Stopwatch]::StartNew(); do { $r = & $b; if ($r) { return $r }; Start-Sleep -Milliseconds 20 } while ($t.Elapsed.TotalSeconds -lt $s) }
function Show([int]$w = 1920, [int]$h = 1080, [string]$name = "one") { Ours "show $w $h $name"; if (-not (Wait-For { Win $script:h } 5)) { throw "our window didn't come" } }
function Key([int]$vk) { [void][T]::PostMessage([IntPtr]$script:h, 0x100, $vk, 0) }
function Fail([string]$t) { $script:fails += $t }
function Expect([bool]$ok, [string]$t) { if (-not $ok) { Fail $t } }
# everything at its place within $s seconds, and still there a moment later
function Settled([string]$what, [double]$s = 3, [long]$skip = 0, [int]$count = -1) {
    $t = [Diagnostics.Stopwatch]::StartNew()
    $n = { @([T]::All() | Where-Object { $_.Ver -ne 0 }).Count }
    $ok = Wait-For { -not [T]::Check((Pids), $skip) -and ($count -lt 0 -or (& $n) -eq $count) } $s
    $took = $t.Elapsed.TotalSeconds
    if ($ok) { Start-Sleep -Milliseconds 300; $ok = -not [T]::Check((Pids), $skip) }
    if (-not $ok) { Fail "${what}: $([T]::Check((Pids), $skip)) ($(& $n) windows, expected $count)" }
    [math]::Round($took, 2)
}
function Order-Is([string]$what, [long[]]$want) {
    $got = @([T]::All() | Where-Object { $_.Ver -ne 0 } | Sort-Object Order, H | ForEach-Object H)
    Expect (($got -join " ") -eq ($want -join " ")) "${what}: order is $got, not $want"
}
function Press([long]$h, [int]$x, [int]$y) {
    [void][T]::SetCursorPos($x, $y); Start-Sleep -Milliseconds 250
    # (a notification can lie over the bottom right corner for a while)
    if (-not (Wait-For { [T]::Over($h, $x, $y) } 20)) { throw "another window is at $x,${y}: $([T]::ClassAt($x, $y))" }
    [T]::mouse_event(2, 0, 0, 0, 0)
    # (on a busy PC Windows hands it over up to seconds later: until then nobody holds the window)
    if (-not (Wait-For { [T]::HasMouse($h) } 8)) { Release; throw "the press didn't arrive" }
    Start-Sleep -Milliseconds 80
}
function Glide([int]$x, [int]$y) {
    $p = New-Object T+POINT; [void][T]::GetCursorPos([ref]$p)
    foreach ($i in 1..12) { [void][T]::SetCursorPos([int]($p.X + ($x - $p.X) * $i / 12), [int]($p.Y + ($y - $p.Y) * $i / 12)); Start-Sleep -Milliseconds 25 }
    Start-Sleep -Milliseconds 150
}
function Release { [T]::mouse_event(4, 0, 0, 0, 0); Start-Sleep -Milliseconds 150 }
# drags window $h so that its top left is at $x,$y, and runs $held before letting go
function Drag([long]$h, [int]$x, [int]$y, [scriptblock]$held) {
    $w = Win $h
    # (where a notification lies over the middle, somewhere else)
    foreach ($f in @(0.5, 0.5), @(0.12, 0.5), @(0.12, 0.25), @(0.5, 0.25)) {
        $cx = [int]($w.X + $w.W * $f[0]); $cy = [int]($w.Y + $w.Ht * $f[1])
        if ([T]::Over($h, $cx, $cy)) { break }
    }
    Press $h $cx $cy
    # (a small first step, as by hand: the window follows from where the drag is noticed)
    [void][T]::SetCursorPos($cx - 6, $cy); Start-Sleep -Milliseconds 60
    try { Glide ($x + $cx - $w.X) ($y + $cy - $w.Y); if ($held) { & $held } } finally { Release }
}
# what is held stays where it is for $ms milliseconds; else: when it moved, from where to where, and whether the drag had begun
function Stays([string]$what, [int]$ms = 1000, [string]$from = (Win $h).Rect) {
    $t = [Diagnostics.Stopwatch]::StartNew(); $begun = [T]::Dragging($h)
    do {
        $now = (Win $h).Rect
        if ($now -ne $from) {
            Start-Sleep -Milliseconds 300
            return Fail "${what}: moved from $from to $now after $($t.ElapsedMilliseconds) ms, then to $((Win $h).Rect); drag begun: $begun, now $([T]::Dragging($h)); $(Get-Date -Format HH:mm:ss.fff)"
        }
        Start-Sleep -Milliseconds 5
    } while ($t.ElapsedMilliseconds -lt $ms)
}
function Outline { [T]::All() | Where-Object { $_.Pid -eq $script:ours.Id -and $_.Cls -eq "TaplineSlot" } }
# With the button down on our window: a real dialog of another program, and Alt+Tab. Whether that takes the mouse away or
# not, afterwards the window lies where it belongs, by itself, and goes on with the others.
function Disturbed([string]$how, [int]$x, [int]$y) {
    $b = Open-Peer; [void](Settled "opened" 4 0 2); $w = Win $h; $box = $null
    Press $h ($w.X + $x) ($w.Y + $y)
    try {
        [void](Peer "close $($b.N)"); Stays "pressed" 300 $w.Rect
        if ($how -eq "dialog") {
            $box = Start-Process powershell.exe '-NoProfile -Command "[void](New-Object -ComObject WScript.Shell).Popup(''A test of the popup stack, it closes by itself.'', 3, ''Tapline check'', 4096)"' -WindowStyle Hidden -PassThru
            if (-not (Wait-For { [T]::All() | Where-Object { $_.Title -eq "Tapline check" } } 10)) { throw "no dialog" }
        } else { [T]::AltTab() }
        Start-Sleep -Milliseconds 700; "${how}: $(if ((Win $h).Rect -eq $w.Rect) { 'held on' } else { 'let go at once' })"
    } finally { Release }
    [void](Settled "$how, let go" 3 0 1)
    if ($box) { [void]$box.WaitForExit(8000) } else { [T]::AltTab() }
    $b = Open-Peer; [void](Settled "$how, the stack goes on" 3 0 2); [void](Peer "close $($b.N)"); [void](Settled "$how, ended" 3 0 1)
}
function Scenario([string]$name, [scriptblock]$body) {
    if ($Only -and $name -notmatch $Only) { return }
    $script:fails = @(); $note = ""
    try { $note = (& $body) -join "; " } catch { Fail "$_ (line $($_.InvocationInfo.ScriptLineNumber))" } finally { [T]::Reserve(0); [T]::Odd(); Release; Stop-Both }
    $ok = -not $script:fails
    $script:results += [pscustomobject]@{ Name = $name; Ok = $ok }
    Write-Host ("{0}  {1}{2}" -f $(if ($ok) { "ok  " } else { "FAIL" }), $name, $(if ($note) { "  ($note)" }))
    $script:fails | ForEach-Object { Write-Host "        $_" }
}

# Windows lets no simulated click through while a program with administrator rights (the Task Manager, say) is in front.
# So Alt+Tab, which one of the checks presses, may lead to nothing but one of two small windows of our own.
$script:fronts = @()
function Is-Blocked { $p = Get-Process -Id ([T]::InFront()) -ErrorAction SilentlyContinue; $p -and -not $p.Path }
function Open-Fronts {
    if (Is-Blocked) { Write-Host "BLOCKED: $((Get-Process -Id ([T]::InFront())).ProcessName) is in front, with administrator rights: click on another window first"; exit 99 }
    foreach ($n in 1..2) {
        $title = "Tapline check, window $n"
        $script:fronts += Start-Process powershell.exe "-NoProfile -Command `"[void](New-Object -ComObject WScript.Shell).Popup('It closes by itself after the checks.', 0, '$title', 65536)`"" -WindowStyle Hidden -PassThru
        $w = Wait-For { [T]::All() | Where-Object { $_.Title -eq $title } } 15; if (-not $w) { throw "no window $n" }
        # (one lies over the other: the title of this one is free as long as it isn't behind)
        if ([T]::InFront() -ne $w.Pid -and [T]::Over($w.H, $w.X + 60, $w.Y + 14)) {
            [void][T]::SetCursorPos($w.X + 60, $w.Y + 14); [T]::mouse_event(2, 0, 0, 0, 0); [T]::mouse_event(4, 0, 0, 0, 0)
        }
        if (-not (Wait-For { [T]::InFront() -eq $w.Pid } 5)) { throw "window $n doesn't come to the front" }
    }
}
function Close-Fronts { foreach ($p in $script:fronts) { if (-not $p.HasExited) { $p.Kill() } }; $script:fronts = @() }

$at = New-Object T+POINT; [void][T]::GetCursorPos([ref]$at)
try { Open-Fronts } catch { Close-Fronts; throw }

Scenario "open and close" {
    Start-Both
    $a = Open-Peer; Show; $b = Open-Peer 640 360
    [void](Settled "opened" 3 0 3); Order-Is "opened" $a.H, $h, $b.H
    [void](Peer "close $($a.N)"); [void](Settled "the peer's closed" 3 0 2)
    Ours "hide"; [void](Settled "ours ended" 3 0 1)
    Start-Sleep 5; Show 1920 1080 "two"; [void](Settled "ours again" 3 0 2); Order-Is "at the end" $b.H, $h
    [void][T]::PostMessage([IntPtr]$h, 0x10, 0, 0); [void](Settled "closed by somebody" 3 0 1)
    Expect ($null -eq (Win $h)) "it is still there"
}
Scenario "another quality keeps the place" {
    Start-Both
    Show; $a = Open-Peer; [void](Settled "opened" 3 0 2); $order = (Win $h).Order
    Ours "hide"; [void](Settled "between" 3 0 1); Show 1280 720; [void](Settled "back" 3 0 2)
    Expect ((Win $h).Order -eq $order) "another number"; Order-Is "back" $h, $a.H
}
Scenario "the phone is turned" {
    Start-Both
    Show 1080 498; $a = Open-Peer; [void](Settled "wide" 3 0 2)
    Ours "show 498 1080 one"; [void](Wait-For { (Win $h).Ht -gt (Win $h).W } 3); [void](Settled "upright" 3 0 2)
    Order-Is "upright" $h, $a.H; (Win $h).Rect
}
Scenario "another size" {
    Start-Both; Ours "corner 2"; [void](Peer "corner 2")
    Show; $a = Open-Peer; [void](Settled "opened" 3 0 2); $w = Win $h
    Press $h ($w.X + 2) ($w.Y + 150); try { Glide ($w.X - 118) ($w.Y + 150) } finally { Release }
    [void](Settled "pulled at its edge" 3 0 2); $n = Win $h
    Expect ($n.W -gt $w.W + 80 -and ($n.Size -shr 32) -eq $n.W) "$($w.W) to $($n.W) wide, published $($n.Size -shr 32)"
    # by the edge that lies at the side of the screen: it stays in the stack, too
    Press $h ($n.X + $n.W - 3) ($n.Y + 150); try { Glide ($n.X + $n.W - 100) ($n.Y + 150) } finally { Release }
    [void](Settled "pulled at the other edge" 3 0 2); Expect ((Win $h).W -lt $n.W - 50) "it isn't smaller"
    [void](Peer "size $($a.N) 4000 1000"); [void](Settled "the peer too big" 3 0 2)
    Ours "size 0.2"; [void](Wait-For { (Win $h).W -lt 400 } 3); [void](Settled "settings" 3 0 2); Order-Is "settings" $h, $a.H
}
Scenario "drag out, others change meanwhile" {
    Start-Both; Ours "corner 2"; [void](Peer "corner 2")
    $a = Open-Peer; Show; $b = Open-Peer; [void](Settled "opened" 3 0 3)
    Drag $h 40 200 {
        $r = (Win $h).Rect; Expect ((Win $h).Ver -ne 0) "left the stack before it was dropped"
        Expect ($null -eq (Outline)) "an outline far away"
        $script:x = Open-Peer
        [void](Settled "opened while it is held" 3 $h 4); Start-Sleep 3
        Expect ((Win $h).Rect -eq $r) "the held window moved from $r to $((Win $h).Rect)"
    }
    [void](Settled "dragged out" 3 0 3); $w = Win $h
    Expect ($w.Ver -eq 0 -and $w.Order -eq 0 -and $w.Corner -eq 0 -and $w.Mon -eq 0 -and $w.Size -eq 0) "values stayed on it"
    Expect ([math]::Abs($w.X - 40) -le 14 -and [math]::Abs($w.Y - 200) -le 14) "it is at $($w.Rect)"
    Order-Is "without it" $a.H, $b.H, $x.H
    [void](Peer "close $($a.N)"); [void](Settled "one closed" 3 0 2); Expect ((Win $h).Rect -eq $w.Rect) "it moved outside"
}
Scenario "hardly moved while the stack changes" {
    Start-Both; Ours "corner 2"; [void](Peer "corner 2")
    $b = Open-Peer; Show; [void](Settled "opened" 3 0 2); $w = Win $h
    Press $h ($w.X + 300) ($w.Y + 150)
    try {
        Glide ($w.X + 270) ($w.Y + 150); Glide ($w.X + 298) ($w.Y + 150)
        $r = (Win $h).Rect; [void](Peer "close $($b.N)"); Stays "hardly moved" 1000 $r
    } finally { Release }
    [void](Settled "let go" 3 0 1)
}
Scenario "pressed while the stack changes" {
    Start-Both; Ours "corner 2"; [void](Peer "corner 2")
    foreach ($what in "closes", "gets smaller", "gets larger") {
        $b = Open-Peer; Show 1920 1080 ($what -replace " "); [void](Settled "opened" 3 0 2); $w = Win $h
        Press $h ($w.X + 300) ($w.Y + 150)
        try {
            Expect (-not [T]::Dragging($h)) "a press alone has begun a drag"
            [void](Peer $(switch ($what) { "closes" { "close $($b.N)" } "gets smaller" { "size $($b.N) 480 150" } default { "size $($b.N) 480 400" } }))
            # (longer than the look at the whole stack every 2 seconds)
            Stays "pressed, the peer's $what" 2500 $w.Rect
            Expect (-not [T]::Dragging($h)) "a drag nobody made"
        } finally { Release }
        [void](Settled "let go, the peer's $what" 3 0 $(if ($what -eq "closes") { 1 } else { 2 }))
        Expect ((Win $h).Ver -ne 0) "it left the stack"; Expect ((Win $h).Y -ne $w.Y) "it didn't go to its new place"
        Ours "hide"; if ($what -ne "closes") { [void](Peer "close $($b.N)") }; [void](Settled "ended" 3 0 0)
    }
}
Scenario "pressed in the middle of a slide" {
    Start-Both; Ours "corner 2"; [void](Peer "corner 2"); $caught = 0
    foreach ($round in 1..6) {
        $b = Open-Peer; Ours "hide"; [void](Settled "ended" 3 0 1); Show 1920 1080 "number$round"; [void](Settled "opened" 3 0 2); $w = Win $h
        # (a place that lies on it before and after)
        [void][T]::SetCursorPos($w.X + 300, $w.Y + 30); Start-Sleep -Milliseconds 250
        [void](Peer "close $($b.N)"); [void](Wait-For { (Win $h).Y -ne $w.Y } 2); [T]::mouse_event(2, 0, 0, 0, 0)
        try { Start-Sleep -Milliseconds 60; $r = Win $h; Stays "pressed at $($r.Y - $w.Y)" 1000 $r.Rect } finally { Release }
        [void](Settled "let go" 3 0 1); if ((Win $h).Y -ne $r.Y) { $caught++ }
        Expect ((Win $h).Ver -ne 0) "it left the stack"
    }
    Expect ($caught -gt 0) "no press came during a slide"; "$caught of 6 during a slide"
}
Scenario "a press that ends without the button" {
    Start-Both; Ours "corner 2"; [void](Peer "corner 2")
    foreach ($how in "cancelled", "hidden", "Esc") {
        $b = Open-Peer; Show 1920 1080 $how; [void](Settled "opened" 3 0 2); $w = Win $h
        Press $h ($w.X + 300) ($w.Y + 150)
        try {
            [void](Peer "close $($b.N)"); Stays "pressed" 300 $w.Rect
            switch ($how) {
                # what menus, dialogs and a locked screen do to the window that has the mouse
                "cancelled" { [void][T]::PostMessage([IntPtr]$h, 0x1F, 0, 0); [void](Settled "cancelled" 1 0 1) }
                "hidden" { Ours "hide"; [void](Settled "hidden" 2 0 0); Show 1920 1080 $how; [void](Settled "there again" 3 0 1) }
                default { Key 0x1B; Stays "Esc" 500 $w.Rect }
            }
        } finally { Release }
        [void](Settled "let go" 3 0 1); $b = Open-Peer; [void](Settled "the stack goes on" 3 0 2)
        Ours "hide"; [void](Peer "close $($b.N)"); [void](Settled "ended" 3 0 0)
    }
}
Scenario "pressed, then a dialog and Alt+Tab" {
    Start-Both; Ours "corner 2"; [void](Peer "corner 2"); Show; foreach ($how in "dialog", "Alt+Tab") { Disturbed $how 300 150 }
}
Scenario "turned while it is dragged outside" {
    Start-Both; Show; [void](Settled "opened" 3 0 1); Drag $h 200 200 $null; [void](Settled "out" 3 0 0)
    Drag $h 260 240 {
        $r = (Win $h).Rect; Ours "picture 498 1080"; Stays "turned" 800 $r
    }
    [void](Wait-For { (Win $h).Ht -gt (Win $h).W } 3); $n = Win $h
    Expect ($n.Ht -gt $n.W -and $n.Ver -eq 0) "not upright after letting go: $($n.Rect)"
}
Scenario "drop between the other app's windows" {
    Start-Both; Ours "corner 2"; [void](Peer "corner 2")
    $b = Open-Peer; $c = Open-Peer; Show; [void](Settled "opened" 3 0 3)
    foreach ($round in 1..2) {
        # first from the stack, then from outside
        $t = Win $c.H; $script:o = $null
        Drag $h ($t.X - 100) ($t.Y + 20) {
            Start-Sleep -Milliseconds 200; $script:o = Outline; $script:held = (Win $c.H).Rect
            Expect ($null -ne $o) "no outline"
            if ($o) { Expect ($o.Ver -eq 0 -and $o.Order -eq 0) "the outline has values" }
        }
        Expect ($held -eq $t.Rect -or $round -eq 1) "the others moved before the drop"
        [void](Settled "dropped ($round)" 3 0 3); Order-Is "dropped ($round)" $b.H, $h, $c.H
        if ($o) { Expect ($o.Rect -eq (Win $h).Rect) "outline at $($o.Rect), window at $((Win $h).Rect)" }
        Expect ($null -eq (Outline)) "the outline stayed"
        if ($round -eq 1) { Drag $h 200 500 $null; [void](Settled "out" 3 0 2); Expect ((Win $h).Ver -eq 0) "not out" }
    }
    $t = Win $b.H; Drag $h ($t.X - 160) ($t.Y - 10) $null; [void](Settled "dropped first" 3 0 3); Order-Is "dropped first" $h, $b.H, $c.H
    $t = Win $h; Drag $b.H ($t.X + 60) ($t.Y - 8) $null; [void](Settled "the peer's dropped" 3 0 3); Order-Is "the peer's dropped" $b.H, $h, $c.H
}
Scenario "alone: out, back near its corner" {
    Start-Ours; Ours "corner 2"; Show; [void](Settled "opened" 3 0 1); $w = Win $h
    Drag $h 300 500 $null; [void](Settled "out" 3 0 0)
    Press $h ((Win $h).X + 2) ((Win $h).Y + 150); try { Glide ((Win $h).X - 100) ((Win $h).Y + 150) } finally { Release }
    Expect ((Win $h).Ver -eq 0 -and (Win $h).W -gt $w.W + 50) "another size outside"
    Drag $h ($w.X - 60) ($w.Y + 30) { Start-Sleep -Milliseconds 200; $script:o = Outline }
    [void](Settled "back" 3 0 1); Expect ((Win $h).Rect -eq $w.Rect) "not as it was: $((Win $h).Rect), not $($w.Rect)"
    Expect ($o -and $o.Rect -eq $w.Rect) "outline at $($o.Rect)"
}
Scenario "full screen" {
    Start-Both
    $b = Open-Peer; Show; $c = Open-Peer; [void](Settled "opened" 3 0 3); $size = (Win $h).Size
    Key 0x7A; $full = Wait-For { (Win $h).W -ge 1920 } 3; Expect ([bool]$full) "not full screen"
    [void](Settled "full screen" 3 $h 3); Expect ((Win $h).Size -eq $size) "published size is not the normal one"
    [void](Peer "close $($b.N)"); [void](Settled "the peer's closed meanwhile" 3 $h 2); Start-Sleep 3
    Expect ((Win $h).W -ge 1920) "it left full screen"
    Ours "show 498 1080 one"; [void](Wait-For { (Win $h).Size -ne $size } 3); [void](Settled "turned meanwhile" 3 $h 2)
    Key 0x1B; [void](Settled "back from full screen" 3 0 2); Order-Is "back" $h, $c.H
    [void](Peer "full $($c.N)"); [void](Settled "the peer's in full screen" 3 $c.H 2)
    [void](Peer "full $($c.N)"); [void](Settled "the peer's back" 3 0 2)
}
Scenario "corner changed in one app" {
    Start-Both
    $a = Open-Peer; Show; $b = Open-Peer; [void](Settled "opened" 3 0 3); $order = (Win $h).Order
    foreach ($n in 2, 1, 3, 4) {
        Ours "corner $n"; [void](Wait-For { (Win $h).Corner -eq $n } 3); [void](Settled "ours in corner $n" 3 0 3)
        [void](Peer "corner $n"); [void](Settled "both in corner $n" 3 0 3)
    }
    Expect ((Win $h).Order -eq $order) "the number changed"; Order-Is "together again" $a.H, $h, $b.H
    Ours "corner 5"; [void](Wait-For { (Win $h).Ver -eq 0 } 3); [void](Settled "in the centre" 3 0 2)
    Ours "corner 4"; [void](Wait-For { (Win $h).Ver -ne 0 } 3); [void](Settled "in the corner again" 3 0 3); Order-Is "at the end" $a.H, $b.H, $h
}
Scenario "the work area changes" {
    Start-Both
    $a = Open-Peer; Show; [void](Settled "opened" 3 0 2); $y = (Win $a.H).Y
    [T]::Reserve(60); Start-Sleep -Milliseconds 300
    $t = Settled "smaller" 4 0 2; Expect ((Win $a.H).Y -eq $y - 60) "it moved by $($y - (Win $a.H).Y), not 60"
    [T]::Reserve(0); $u = Settled "back" 4 0 2; Expect ((Win $a.H).Y -eq $y) "not back"
    "after $t s and $u s"
}
Scenario "both open at once" {
    Start-Both
    foreach ($i in 1..5) {
        Ours "show 1920 1080 number$i"; $b = Open-Peer 320 180; [void](Wait-For { Win $h } 3)
        [void](Settled "pair $i" 4 0 ($i + 1)); Ours "hide"; [void](Wait-For { -not (Win $h) } 3)
    }
}
Scenario "the other app ended by force" {
    Start-Both
    $took = foreach ($i in 1..3) {
        if ($i -gt 1) { Start-Peer }
        $b = Open-Peer; Show 1920 1080 "number$i"; [void](Settled "opened" 3 0 2)
        $script:peerp.Kill(); $script:peerp.WaitForExit(); Settled "gap closed" 4 0 1
        [void][T]::PostMessage([IntPtr]$h, 0x10, 0, 0); [void](Wait-For { -not (Win $h) } 3)
    }
    "closed after $($took -join ', ') s"
}
Scenario "ours ends" {
    Start-Both
    Show; $a = Open-Peer; [void](Settled "opened" 3 0 2)
    $script:ours.StandardInput.WriteLine("quit"); "gap closed after $(Settled 'quit' 1.5 0 1) s"
    Expect ($script:ours.WaitForExit(5000)) "still running"
}
Scenario "closed while OBS goes on" {
    Start-Both; Ours "taken 1"
    Show; $a = Open-Peer; [void](Settled "opened" 3 0 2)
    [void][T]::PostMessage([IntPtr]$h, 0x10, 0, 0); [void](Settled "put away" 3 0 1)
    Expect ($null -eq (Win $h)) "it is still there"; Expect ((Ask $ours "closed") -eq "no") "the video ended"
    Ours "picture 1280 720"; Start-Sleep 3; [void](Settled "another size meanwhile" 3 0 1)
    Expect ($null -eq (Win $h)) "another size has brought it back"
    Ours "again"; [void](Settled "Show window" 3 0 2); Expect ($null -ne (Win $h)) "it isn't back"
    Ours "taken 0"; [void][T]::PostMessage([IntPtr]$h, 0x10, 0, 0); [void](Settled "closed" 3 0 1)
    Expect ((Ask $ours "closed") -eq "yes") "the video goes on"
}
Scenario "values nobody should have" {
    Start-Both
    Show; [void](Settled "opened" 3 0 1); $w = Win $h; $far = [ulong]::MaxValue; $size = ([ulong]480 -shl 32) + 270
    # order, corner, monitor, size, version: none of them counts
    foreach ($v in @(0, 4, $w.Mon, $size, 1), @(5, 0, $w.Mon, $size, 1), @(5, 9, $w.Mon, $size, 1), @(5, $far, $w.Mon, $size, 1),
        @(5, 4, 0, $size, 1), @(5, 4, 1, $size, 1), @(5, 4, $w.Mon, 0, 1), @(5, 4, $w.Mon, 270, 1), @(5, 4, $w.Mon, $size, 0)) {
        [T]::Odd([ulong[]]$v); Start-Sleep -Milliseconds 2300
        Expect ((Win $h).Rect -eq $w.Rect) "moved to $((Win $h).Rect) by $v"
    }
    # these do, and it stays on the screen
    foreach ($v in @(1, 4, $w.Mon, $far, $far), @($far, 4, $w.Mon, $far, 1), @(1, 4, $w.Mon, $size, 77)) {
        [T]::Odd([ulong[]]$v); Start-Sleep -Milliseconds 2300; $n = Win $h
        Expect ($null -ne $n -and $n.X -ge 0 -and $n.Y -ge 0 -and $n.W -eq $w.W) "at $($n.Rect) by $v"
    }
    [T]::Odd(); Start-Sleep -Milliseconds 2300; Expect ((Win $h).Rect -eq $w.Rect) "not back: $((Win $h).Rect)"
}
Scenario "no endless messages" {
    Start-Both
    $a = Open-Peer; Show; $b = Open-Peer; [void](Settled "opened" 3 0 3); Start-Sleep 3
    $s = Peer "stats"; Start-Sleep 10; $e = Peer "stats"
    Expect ($s -eq $e) "counts went from $s to $e while nothing happened"
    Ours "hide"; [void](Settled "ended" 3 0 2); Start-Sleep 3; $f = Peer "stats"
    $n = [int]($f -split " ")[0] - [int]($e -split " ")[0]; Expect ($n -le 4) "$n messages for one end"
    "received, posted, moved: $e, steady for 10 s; one end brought $n"
}
# --- the mini player of the app ---
function Settings-File { Join-Path $script:data "$Product\app.json" }
function Saved { Get-Content (Settings-File) -Raw | ConvertFrom-Json }
# $values: more settings; without them those of the last time
function Start-App([hashtable]$values) {
    if ($null -ne $values) {
        $script:data = Join-Path ([IO.Path]::GetTempPath()) "tapline-stack-$PID-$([guid]::NewGuid().ToString('N').Substring(0, 6))"
        [void](New-Item -ItemType Directory -Force (Split-Path (Settings-File)))
        $values.miniPlayer = $true; $values | ConvertTo-Json | Set-Content (Settings-File)
    }
    $i = [Diagnostics.ProcessStartInfo]::new($App, "--tray"); $i.UseShellExecute = $false; $i.Environment["LOCALAPPDATA"] = $script:data
    $script:player = [Diagnostics.Process]::Start($i)
    $w = Wait-For { [T]::All() | Where-Object { $_.Pid -eq $script:player.Id -and $_.Title -eq "Tapline mini player" } } 15
    if (-not $w) { throw "the mini player didn't come" }
    $script:h = [long]$w.H; Start-Sleep -Milliseconds 700
}
function Stop-App { $script:player.Kill(); [void]$script:player.WaitForExit(5000); $script:player = $null }
# by its title: only there it can be dragged
function Drag-Mini([int]$x, [int]$y, [scriptblock]$held) {
    $w = Win $h; $cx = [int]($w.X + $w.W * 0.45); $cy = [int]($w.Y + $w.Ht * 0.25)
    Press $h $cx $cy; [void][T]::SetCursorPos($cx - 12, $cy); Start-Sleep -Milliseconds 100
    try { Glide ($x + $cx - $w.X) ($y + $cy - $w.Y); if ($held) { & $held } } finally { Release }
}
# opens its menu, and takes the entry that these keys lead to (0x28: down, 0x26: up)
function Menu-Mini([byte[]]$keys) {
    $w = Win $h; [void][T]::SetCursorPos([int]($w.X + $w.W * 0.45), [int]($w.Y + $w.Ht * 0.25)); Start-Sleep -Milliseconds 200
    [T]::mouse_event(8, 0, 0, 0, 0); [T]::mouse_event(16, 0, 0, 0, 0)
    if (-not (Wait-For { [T]::All() | Where-Object { $_.Cls -eq "#32768" -and $_.Pid -eq $script:player.Id } } 3)) { throw "no menu" }
    Start-Sleep -Milliseconds 200; foreach ($k in $keys) { [T]::Type($k); Start-Sleep -Milliseconds 60 }; [T]::Type(0x0D); Start-Sleep -Milliseconds 400
}
if ($App) {
    Scenario "mini player: its menu, another height, full screen, its end" {
        Start-Peer; [void](Peer "corner 2"); $a = Open-Peer; Start-App @{ videoCorner = "top-right" }; $mini = $h; $b = Open-Peer
        Start-Ours; Ours "corner 2"; Show; $video = $h; $script:h = $mini; [void](Settled "all four" 4 0 4)
        # always on top off and on: the same place
        $r = (Win $mini).Rect; Expect ([T]::OnTop($mini)) "it isn't on top"
        Menu-Mini 0x28; [void](Settled "not on top" 3 0 4); Start-Sleep 1; Expect (-not [T]::OnTop($mini)) "it is still on top"
        Menu-Mini 0x28; Start-Sleep 1; Expect ([T]::OnTop($mini) -and (Win $mini).Rect -eq $r) "not on top again, or at $((Win $mini).Rect), not $r"
        # the line below it comes and goes: those after it make room
        $w = Win $mini; [T]::Resize($mini, $w.W, $w.Ht + 18); [void](Settled "higher" 3 0 4)
        $n = Win $mini; Expect ($n.Ht -eq $w.Ht + 18 -and ($n.Size -band [uint32]::MaxValue) -eq $n.Ht) "it is $($n.Ht) high, and says $($n.Size -band [uint32]::MaxValue)"
        [T]::Resize($mini, $w.W, $w.Ht); [void](Settled "lower" 3 0 4); Expect ((Win $mini).Rect -eq $r) "not back"
        # out, and "Back to stack": to its end
        Drag-Mini 60 300 $null; [void](Settled "out" 3 0 3); Expect ((Win $mini).Ver -eq 0) "it is still in the stack"
        Menu-Mini 0x28, 0x28; [void](Settled "Back to stack" 3 0 4); Order-Is "Back to stack" $a.H, $b.H, $video, $mini
        Start-Sleep 1; Expect ((Saved).miniPlayerInStack -eq $true) "not saved that it's in"
        # the video in full screen and back
        $r = (Win $mini).Rect; $script:h = $video; Key 0x7A; [void](Wait-For { (Win $video).W -ge 1920 } 3); [void](Settled "full screen" 3 $video 4)
        Expect ((Win $mini).Rect -eq $r) "it moved with the full screen"; Key 0x1B; [void](Settled "back from it" 3 0 4); $script:h = $mini
        # hidden (the last entry), then ended by force
        Menu-Mini 0x26; [void](Settled "hidden" 1.5 0 3); Expect ($null -eq (Win $mini)) "it is still there"; Start-Sleep -Milliseconds 600
        Expect ((Saved).miniPlayer -eq $false) "not saved that it's hidden"; Stop-App
        Start-App @{ videoCorner = "top-right" }; [void](Settled "a new one" 4 0 4); Stop-App; "gap closed $(Settled 'ended by force' 4 0 3) s after its end"
    }
    Scenario "mini player: with the video and another app" {
        Start-App @{ videoCorner = "top-right" }; $mini = $h
        Start-Ours; Ours "corner 2"; Show; $video = $h; Start-Peer; [void](Peer "corner 2"); $b = Open-Peer
        [void](Settled "all three" 4 0 3); Order-Is "all three" $mini, $video, $b.H
        Expect ((Win $mini).Ver -ne 0) "the mini player isn't in the stack"
        # out, while the others change
        $script:h = $mini
        Drag-Mini 60 300 { $r = (Win $mini).Rect; [void](Peer "close $($b.N)"); Stays "held" 1500 $r }
        [void](Settled "out" 3 0 1); $w = Win $mini; Expect ($w.Ver -eq 0) "it is still in the stack"
        Start-Sleep 1; $s = Saved; Expect ($s.miniPlayerInStack -eq $false -and $s.miniPlayerX -eq $w.X -and $s.miniPlayerY -eq $w.Y) "saved: $s"
        # there again after a new start
        Stop-App; Start-App; Expect ((Win $h).Rect -eq $w.Rect -and (Win $h).Ver -eq 0) "after a new start at $((Win $h).Rect), not $($w.Rect)"
        # in again, before the video
        $v = Win $video; Drag-Mini ($v.X + $v.W - $w.W) ($v.Y - 20) { $script:o = [T]::All() | Where-Object { $_.Pid -eq $script:player.Id -and $_.Cls -eq "TaplineSlot" } }
        Expect ($null -ne $o) "no outline"; [void](Settled "in again" 3 0 2); Order-Is "in again" $h, $video
        Start-Sleep 1; Expect ((Saved).miniPlayerInStack -eq $true) "not saved that it's in"
    }
    Scenario "mini player: pressed while the stack changes" {
        Start-Peer; [void](Peer "corner 2"); $b = Open-Peer; Start-App @{ videoCorner = "top-right" }; [void](Settled "opened" 4 0 2); $w = Win $h
        # on its title, on its empty edge
        foreach ($f in @(0.45, 0.25), @(0.45, 0.97)) {
            Press $h ([int]($w.X + $w.W * $f[0])) ([int]($w.Y + $w.Ht * $f[1]))
            try { [void](Peer "close $($b.N)"); Stays "pressed at $f" 2500 $w.Rect } finally { Release }
            [void](Settled "let go" 3 0 1)
            # (behind the peer's again)
            $b = Open-Peer; $t = Win $h; Drag-Mini ($t.X) ((Win $b.H).Y + 200) $null; [void](Settled "again" 3 0 2); $w = Win $h
        }
    }
    Scenario "mini player: a press that ends without the button" {
        Start-Peer; [void](Peer "corner 2"); $b = Open-Peer; Start-App @{ videoCorner = "top-right" }; [void](Settled "opened" 4 0 2); $w = Win $h
        Press $h ([int]($w.X + $w.W * 0.45)) ([int]($w.Y + $w.Ht * 0.25))
        try {
            [void](Peer "close $($b.N)"); Stays "pressed" 300 $w.Rect
            [void][T]::PostMessage([IntPtr]$h, 0x1F, 0, 0); [void](Settled "cancelled" 1 0 1)
        } finally { Release }
        $b = Open-Peer; [void](Settled "the stack goes on" 3 0 2)
    }
    Scenario "mini player: pressed, then a dialog and Alt+Tab" {
        Start-Peer; [void](Peer "corner 2"); Start-App @{ videoCorner = "top-right" }; $w = Win $h
        foreach ($how in "dialog", "Alt+Tab") { Disturbed $how ([int]($w.W * 0.45)) ([int]($w.Ht * 0.25)) }
    }
    Scenario "mini player: a place from before, the centre" {
        Start-App @{ miniPlayerX = 300; miniPlayerY = 400 }; $w = Win $h
        Expect ($w.X -eq 300 -and $w.Y -eq 400 -and $w.Ver -eq 0) "it is at $($w.Rect)"; Stop-App
        Start-App @{ videoCorner = "centre" }; [void](Settled "the centre" 3 0 1); Expect ((Win $h).Corner -eq 4) "in corner $((Win $h).Corner)"
    }
}
Close-Fronts
[void][T]::SetCursorPos($at.X, $at.Y)
$bad = @($script:results | Where-Object { -not $_.Ok }).Count
Write-Host "$($script:results.Count - $bad) of $($script:results.Count) passed"
exit $bad
