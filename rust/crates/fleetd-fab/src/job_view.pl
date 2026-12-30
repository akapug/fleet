# job.view report (crate::job_view): run a job's sandbox as it is, and say which paths outside its list the job used.
# Args: the kinds and the list, the record file, how many words stand before bwrap, then the sandbox's command line.
# Each path outside the list is bound on itself in the job's own mount namespace, so it is a mount of its own; a mount marked
# with MNT_EXPIRE loses the mark at its next use, so what is still marked when the job is over was never used. The job pays
# for the mounts at its start and for nothing after. Whatever fails here is said once, and the job runs all the same.
# It also starts the sandbox again when a mount of the node went away while bwrap was making it and the command had not
# begun: bwrap reads the list of mounts and then remounts each, and a container's daemon takes its own away in between.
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
  map({ $_ => 2 } qw(--bind --ro-bind --dev-bind --bind-try --ro-bind-try --dev-bind-try --symlink --setenv --file --bind-data --ro-bind-data --chmod)), '--overlay' => 3);
my (%own, $at, @read);    # @read: the descriptors bwrap reads to their end, rewound for another start
for (my $i = $pre + 1; $i < @cmd && $cmd[$i] ne '--'; $i++) {
  my $n = $words{$cmd[$i]} or next;
  my $to = $cmd[$i + $n];
  push @read, $cmd[$i + 1] if $cmd[$i] =~ /^--(args|file|bind-data|ro-bind-data)$/;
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

my ($why, $out, %told, $up_r, $up_w, $go_r, $go_w, $in_r, $in_w, $err, $cap, $kid, $rc);
$why = 'this processor' unless $SETNS;
sub pipes { pipe($up_r, $up_w) && pipe($go_r, $go_w) && pipe($in_r, $in_w) }
$why //= 'pipes' unless pipes();
$why //= 'no --dev-bind / / to watch' unless defined $at;
if (!defined $why) { splice @cmd, $at, 0, map { ('--dev-bind', $_, $_) } @units }
my @plain = @cmd;
# Until the command begins, what bwrap says on stderr is kept in a file and then passed on; the command gets the real one.
my $passed = 0;
sub passed_on {
  return '' unless $cap; my $t = '';
  sysseek $cap, $passed, 0; 1 while sysread $cap, $t, 4096, length $t;
  $passed += length $t; syswrite STDERR, $t; $t
}
my $LOST = qr{^bwrap: Can't bind mount .*: Unable to apply mount flags: remount ".*": (?:Invalid argument|No such file or directory)$}m;
for (my $again = 0;; $again++) {
  my $unbegun;
  @cmd = @plain;
  if (!defined $why) {
    ($cap, $err, $passed) = (undef, undef, 0);
    ($cap, $err) = () unless open($cap, '+>', undef) && open($err, '>&', \*STDERR);
    splice @cmd, $pre + 1, 0, '--info-fd', fileno $in_w;
    my ($i) = grep { $cmd[$_] eq '--' } $pre + 1 .. $#cmd;
    splice @cmd, $i + 1, 0, $^X, '-e', 'my ($u, $g, $e) = splice @ARGV, 0, 3; if ($e >= 0) { open STDERR, ">&", $e; open my $c, ">&=", $e; close $c } open my $w, ">&=", $u; open my $r, "<&=", $g; syswrite $w, "x"; sysread $r, my $b, 1; close $w; close $r; exec { $ARGV[0] } @ARGV; print STDERR "bwrap: execvp $ARGV[0]: $!\n"; exit 1', '--', fileno $up_w, fileno $go_r, $err ? fileno $err : -1;
  }
  $kid = fork;
  if (!defined $kid) { says("the job was not started: fork: $!"); exit 97 }
  if (!$kid) {
    syscall($PRCTL, 1, 9, 0, 0, 0) if $SETNS;
    close $_ for grep { defined } $up_r, $go_w, $in_r;
    if ($cap) { open STDERR, '>&', $cap; close $cap }
    exec { $cmd[0] } @cmd; says("the job was not started: $cmd[0]: $!"); exit 97;
  }
  close $_ for grep { defined } $up_w, $go_r, $in_w, $err;
  if (!defined $why) {
    local $SIG{PIPE} = 'IGNORE';
    my ($info, $x, $u, $m) = ('');
    my $got = sysread $up_r, $x, 1;
    if ($got) {    # the sandbox stands, and its command waits
      passed_on();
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
    else { $why = 'the sandbox did not start'; $unbegun = defined $got }    # end of file: it never wrote its byte
  }
  close $go_w if defined $go_w;
  waitpid $kid, 0; $rc = $?;
  my $said = passed_on();
  last unless $unbegun && $again < 3 && $rc == 1 << 8 && $said =~ $LOST && pipes();
  says("a mount of this node went away while the sandbox was being made, and the job's command had not begun: starting the sandbox again (" . ($again + 1) . ' of 3)');
  for my $fd (@read) { if (open my $h, '<&', $fd + 0) { sysseek $h, 0, 0 } }
  $why = undef;
}
# bwrap gave up before its command began (12-29: a mount of the box's containerd went while bwrap bound /): the box's end, not the job's.
if (defined $why && $why eq 'the sandbox did not start' && $rc && !($rc & 127)) { says("refused before work: $why"); exit 97 }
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
