$ErrorActionPreference='Stop';$T=$true;$F=$false
$sid=[Security.Principal.WindowsIdentity]::GetCurrent().User
$base=[Environment]::GetFolderPath('LocalApplicationData')
$svRe='^(0|[1-9]\d*)\.(0|[1-9]\d*)\.(0|[1-9]\d*)(?:-((?:0|[1-9]\d*|\d*[A-Za-z-][0-9A-Za-z-]*)(?:\.(?:0|[1-9]\d*|\d*[A-Za-z-][0-9A-Za-z-]*))*))?(?:\+([0-9A-Za-z-]+(?:\.[0-9A-Za-z-]+)*))?$'
function Attr($p){[IO.File]::GetAttributes($p)}
function Exists($p){try{[void](Attr $p);$T}catch [IO.FileNotFoundException],[IO.DirectoryNotFoundException]{$F}}
function SafeBase{
if($base -notmatch '^[A-Za-z]:\\'){exit 71}
if([IO.DriveInfo]::new([IO.Path]::GetPathRoot($base)).DriveType -ne 'Fixed'){exit 71}
for($p=$base;$p;$p=[IO.Path]::GetDirectoryName($p)){$f=Attr $p;if(($f -band 1024) -or !($f -band 16)){exit 71}}}
function Private($p,$d){
$f=Attr $p;if(($f -band 1024) -or ([bool]($f -band 16) -ne $d)){exit 71}
$a=if($d){[IO.Directory]::GetAccessControl($p)}else{[IO.File]::GetAccessControl($p)}
$t=[Security.Principal.SecurityIdentifier];$r=$a.GetAccessRules($T,$T,$t)
if(!$a.AreAccessRulesProtected -or $a.GetOwner($t).Value -ne $sid.Value -or $r.Count -ne 1 -or $r[0].IdentityReference.Value -ne $sid.Value -or $r[0].AccessControlType -ne 'Allow' -or $r[0].FileSystemRights -ne 'FullControl'){exit 71}}
function RequireArchitecture{$a=[Environment]::GetEnvironmentVariable('PROCESSOR_ARCHITECTURE','Machine');if($a -notin 'AMD64','ARM64'){exit 70};$a}
function Tgt($a){if($a -eq 'AMD64'){'x86_64-pc-windows-msvc'}else{'aarch64-pc-windows-msvc'}}
function SemVerGt($a,$b){
if(!$b){return $T}
$null=$a -cmatch $svRe;$ma=$Matches.Clone();$null=$b -cmatch $svRe;$mb=$Matches
foreach($i in 1..3){if($ma[$i] -ne $mb[$i]){return [uint64]$ma[$i] -gt [uint64]$mb[$i]}}
$pa=$ma[4];$pb=$mb[4];if(!$pa -and !$pb){return $F};if(!$pa){return $T};if(!$pb){return $F}
$sa=$pa -split '\.';$sb=$pb -split '\.'
for($i=0;$i -lt [Math]::Min($sa.Length,$sb.Length);$i++){
$x=$sa[$i];$y=$sb[$i];$nx=$x -match '^\d+$';$ny=$y -match '^\d+$'
if($nx -and $ny){if($x -ne $y){return [uint64]$x -gt [uint64]$y}}
elseif($nx){return $F}elseif($ny){return $T}
else{$c=[string]::CompareOrdinal($x,$y);if($c){return $c -gt 0}}}
$sa.Length -gt $sb.Length}
function PathCmd($n){(Get-Command $n -CommandType Application -EA 0|Select -First 1).Source}
function PathDaemon{PathCmd 'corvidd.exe'}
function PathCli{PathCmd 'corvid.exe'}
function ManagedDaemon{
SafeBase;$s=Join-Path $base 'Corvid\daemon\daemon-bin'
if(Exists $s){
Private $s $T;$t=Tgt (RequireArchitecture);$bv=$null;$be=$null
foreach($d in [IO.Directory]::GetDirectories($s)){
$v=[IO.Path]::GetFileName($d);if($v -cnotmatch $svRe){continue};Private $d $T
$td=Join-Path $d $t;if(!(Exists $td)){continue};Private $td $T
$e=Join-Path $td 'corvidd.exe';if(!(Exists $e)){continue};Private $e $F
if(SemVerGt $v $bv){$bv=$v;$be=$e}}
if($be){return $be}}
$d=Join-Path $base 'Corvid-SSH';if(!(Exists $d)){return};Private $d $T
$e=Join-Path $d 'corvid.exe';if(!(Exists $e)){return};Private $e $F;$e}
function RunDaemon($exe,$arguments){
if(!$exe){[Console]::Error.WriteLine('corvid: not found');exit 127}
$s=[Diagnostics.ProcessStartInfo]::new($exe,$arguments);$s.UseShellExecute=$F
$p=[Diagnostics.Process]::Start($s);try{$p.WaitForExit();exit $p.ExitCode}finally{$p.Dispose()}}
