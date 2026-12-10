if(PathDaemon){exit 74}
$t=Tgt (RequireArchitecture);if($targetVer -cnotmatch $svRe){exit 72}
function Restrict($a){$a.SetOwner($sid);$a.SetAccessRuleProtection($T,$F);$a.AddAccessRule([Security.AccessControl.FileSystemAccessRule]::new($sid,'FullControl','Allow'))}
function EnsureDir($p,$v){
if(Exists $p){if($v){Private $p $T}else{$f=Attr $p;if(($f -band 1024) -or !($f -band 16)){exit 71}}}
else{$a=[Security.AccessControl.DirectorySecurity]::new();Restrict $a;[void][IO.Directory]::CreateDirectory($p,$a);if($v){Private $p $T}}}
function Matches($p){
Private $p $F;$f=[IO.File]::OpenRead($p);$h=[Security.Cryptography.SHA256]::Create()
try{$a=[BitConverter]::ToString($h.ComputeHash($f)).Replace('-','');$f.Length -eq $size -and $a -eq $sha}
finally{$h.Dispose();$f.Dispose()}}
if($size -lt 1 -or $size -gt 33554432 -or $sha -cnotmatch '^[0-9a-f]{64}$'){exit 72}
$tar=Join-Path ([Environment]::SystemDirectory) 'tar.exe';if(![IO.File]::Exists($tar)){exit 75}
SafeBase
$c=Join-Path $base 'Corvid';$dd=Join-Path $c 'daemon';$s=Join-Path $dd 'daemon-bin';$vd=Join-Path $s $targetVer;$dir=Join-Path $vd $t
EnsureDir $c $F;EnsureDir $dd $T;EnsureDir $s $T;EnsureDir $vd $T;EnsureDir $dir $T
$exe=Join-Path $dir 'corvidd.exe'
$ext=if($version){'.exe'}else{'.tmp'}
$stage=Join-Path $dir ('.corvidd-'+[Guid]::NewGuid().ToString('N')+$ext)
$acl=[Security.AccessControl.FileSecurity]::new();Restrict $acl
try{
$file=[IO.FileStream]::new($stage,'CreateNew','Write','None',65536,'None',$acl)
try{
$st=[Diagnostics.ProcessStartInfo]::new($tar,'-xOf - -- corvid.exe');$st.UseShellExecute=$F;$st.RedirectStandardOutput=$T
$pr=[Diagnostics.Process]::Start($st)
try{
$sr=$pr.StandardOutput.BaseStream;$left=$size;$buf=[byte[]]::new(65536)
while($left -gt 0){$n=$sr.Read($buf,0,[Math]::Min($left,$buf.Length));if(!$n){exit 72};$file.Write($buf,0,$n);$left-=$n}
if($sr.ReadByte() -ne -1){exit 72};$pr.WaitForExit();if($pr.ExitCode){exit 72};$file.Flush($T)
}finally{if(!$pr.HasExited){$pr.Kill()};$pr.Dispose()}
}finally{$file.Dispose()}
if(!(Matches $stage)){exit 72}
if($version){$arg="upgrade --ssh --managed-ssh-from $version";if($hostId){$arg+=" --expected-host $hostId"};RunDaemon $stage $arg}
try{[IO.File]::Move($stage,$exe)}catch [IO.IOException]{if(!(Exists $exe)){throw};if(!(Matches $exe)){exit 74}}
}finally{try{[IO.File]::Delete($stage)}catch{}}
