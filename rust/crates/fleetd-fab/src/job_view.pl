# job.view report (crate::job_view): run a job's sandbox as it is, and say which paths outside its list the job used.
# Args: the kinds and the list, the record file, how many words stand before bwrap, then the sandbox's command line.
# Each path outside the list is bound on itself in the job's own mount namespace, so it is a mount of its own; a mount marked
# with MNT_EXPIRE loses the mark at its next use, so what is still marked when the job is over was never used. The job pays
# for the mounts at its start and for nothing after. Whatever fails here is said once, and the job runs all the same.
use strict; use filetest 'access';
my ($list, $rec, $pre, @cmd) = @ARGV;
$^F = 1000;    # the pipes below reach the sandbox by number
my ($SETNS, $UMOUNT) = do { my $m = readpipe('uname -m'); $m =~ /^x86_64/ ? (308, 166) : $m =~ /^aarch64/ ? (268, 39) : () };
my $PRCTL = ($SETNS || 0) == 308 ? 157 : 167;
sub says { syswrite STDOUT, "fabd-node: $_[0]\n" }
# As bwrap --die-with-parent: this process stands where bwrap did.
syscall($PRCTL, 1, 9, 0, 0, 0) if $SETNS;

# What the sandbox itself puts somewhere: nothing under those is the box's.
my %words = (map({ $_ => 1 } qw(--tmpfs --dir --proc --dev --mqueue --chdir --args --size --perms --unsetenv --remount-ro --overlay-src --lock-file)),
  map({ $_ => 2 } qw(--bind --ro-bind --dev-bind --bind-try --ro-bind-try --dev-bind-try --symlink --setenv --file --bind-data --ro-bind-data --chmod)));
my (%own, $at);
for (my $i = $pre + 1; $i < @cmd && $cmd[$i] ne '--'; $i++) {
  my $n = $words{$cmd[$i]} or next;
  my $to = $cmd[$i + $n];
  if ($cmd[$i] eq '--dev-bind' && $to eq '/') { $at //= $i + 3 }
  elsif ($cmd[$i] !~ /^--(chdir|args|size|perms|setenv|unsetenv)$/) { $to =~ s{(?<=.)/+$}{}; $own{$to} = 1 }
  $i += $n;
}
my ($kinds) = split ' ', $list;
my %listed = map { $_ => 1 } map { glob } grep { m{^/} } split ' ', $list;
my %above;
sub above { my $p = $_[0]; while ($p =~ s{/[^/]*$}{} && $p ne '') { last if $above{$p}++ } }
above($_) for keys %listed, keys %own;
if (open my $m, '<', '/proc/self/mountinfo') { while (<$m>) { my $p = (split ' ')[4]; $p =~ s/\\([0-7]{3})/chr oct $1/ge; above($p) } }
my (@units, $over);
sub walk {
  my $d = $_[0]; opendir(my $h, $d eq '' ? '/' : $d) or return;
  for my $e (sort readdir $h) {
    next if $e eq '.' || $e eq '..';
    my $p = "$d/$e";
    next if $listed{$p} || $own{$p} || -l $p;
    if ($above{$p} && -d $p) { walk($p); next }
    next unless -r $p || -w $p || -x $p;
    if (@units < 200) { push @units, $p } else { $over++ }
  }
}
eval { walk('') if $SETNS && defined $at };

my ($why, $out, %told, $up_r, $up_w, $go_r, $go_w, $in_r, $in_w);
$why = 'this processor' unless $SETNS;
$why //= 'pipes' unless pipe($up_r, $up_w) && pipe($go_r, $go_w) && pipe($in_r, $in_w);
$why //= 'no --dev-bind / / to watch' unless defined $at;
if (!defined $why) {
  splice @cmd, $at, 0, map { ('--dev-bind', $_, $_) } @units;
  splice @cmd, $pre + 1, 0, '--info-fd', fileno $in_w;
  my ($i) = grep { $cmd[$_] eq '--' } $pre + 1 .. $#cmd;
  splice @cmd, $i + 1, 0, $^X, '-e', 'my ($u, $g) = splice @ARGV, 0, 2; open my $w, ">&=", $u; open my $r, "<&=", $g; syswrite $w, "x"; sysread $r, my $b, 1; close $w; close $r; exec { $ARGV[0] } @ARGV; print STDERR "bwrap: execvp $ARGV[0]: $!\n"; exit 1', '--', fileno $up_w, fileno $go_r;
}
my $kid = fork;
if (!defined $kid) { says("the job was not started: fork: $!"); exit 97 }
if (!$kid) {
  syscall($PRCTL, 1, 9, 0, 0, 0) if $SETNS;
  close $_ for grep { defined } $up_r, $go_w, $in_r;
  exec { $cmd[0] } @cmd; says("the job was not started: $cmd[0]: $!"); exit 97;
}
close $_ for grep { defined } $up_w, $go_r, $in_w;
if (!defined $why) {
  local $SIG{PIPE} = 'IGNORE';
  my ($info, $x, $u, $m) = ('');
  if (sysread $up_r, $x, 1) {    # the sandbox stands, and its command waits
    # bwrap wrote it before it let the sandbox go on; what stands in its place and writes none must not hold the job.
    vec(my $ready = '', fileno $in_r, 1) = 1;
    sysread $in_r, $info, 4096 if select($ready, undef, undef, 2) > 0;
    if ($info !~ /"child-pid"\s*:\s*(\d+)/) { $why = 'bwrap named no process' }
    elsif (!open($u, '<', "/proc/$1/ns/user") || !open($m, '<', "/proc/$1/ns/mnt")) { $why = "its namespaces: $!" }
    # The record is opened first: its path is hidden in there.
    elsif (!open($out, '>', $rec)) { $why = "its record: $!" }
    elsif (syscall($SETNS, fileno $u, 0) || syscall($SETNS, fileno $m, 0)) { $why = "setns: $!" }
    else { for my $p (@units) { my $q = $p; $told{$p} = 1 if syscall($UMOUNT, $q, 12) == -1 && $! == 11 } }
    syswrite $go_w, 'x';
  }
  else { $why = 'the sandbox did not start' }
}
close $go_w if defined $go_w;
waitpid $kid, 0; my $rc = $?;
if (defined $why) { says("job.view report: which paths outside its list this job used is unknown: $why") }
else {
  my @used = grep { my $q = $_; $told{$_} && syscall($UMOUNT, $q, 12) != 0 } @units;
  my $blind = @units - keys(%told) + ($over || 0);
  my @names = map { m{^[A-Za-z0-9._/+\@:-]+$} ? $_ : '?' } @used;
  my $line = ''; my $cut = 0;
  for (@names) { if (length($line) + length > 1300) { $cut++ } else { $line .= ($line eq '' ? '' : ',') . $_ } }
  print $out scalar(@used), ' ', scalar(@units), ' ', $blind, ' ', ($line eq '' ? '-' : $line), "\n"; close $out;
  says('job.view report: this job used ' . @used . ' of ' . @units . " paths outside its list ($kinds), which job.view enforce would hide: " . ($line =~ s/,/ /gr) . ($cut ? " and $cut more" : '')) if @used;
  says("job.view report: $blind more paths outside its list could not be watched") if $blind;
}
exit($rc & 127 ? 128 + ($rc & 127) : $rc >> 8);
