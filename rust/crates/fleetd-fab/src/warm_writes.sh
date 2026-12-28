# TERM itself can end a copy. Both stop paths record before signalling; only the
# runner, still holding the slot lock after the payload exits, may unlink anything.
_fab_writes() { # attempt log prefix, attempt id, [leased slot at finish]
  local b=$1
  [ -f "$b.warm" ] && [ ! -e "$b.exit" ] || return 0
  if [ "$#" = 2 ]; then [ ! -e "$b.writes" ] || return 0
  else [ -f "$b.writes" ] || return 0; fi
  # One bounded process per pass, never a command per descriptor or a target walk.
  timeout -s KILL 0.25 /usr/bin/perl - "$@" 2>/dev/null <<'FAB_WRITES' || echo 'fabd-node: warm target writers unread or timed out' >> "$b.log"
use strict;
use Cwd qw(realpath);
use Fcntl qw(O_DIRECTORY O_NOFOLLOW O_RDONLY O_CREAT O_EXCL O_WRONLY);
my ($base, $att, $slot) = @ARGV;
sub contents {
    open my $f, '<', $_[0] or return '';
    local $/; return scalar(<$f>) // '';
}
sub identity {
    my @s = stat($_[0]); return @s ? "$s[0]:$s[1]" : '';
}
my $note = "$base.writes";
if (!defined $slot) {
    my ($root, $alias) = split /\n/, contents("$base.warm");
    die unless $root && -d $root && !-l $root;
    $root = realpath($root) or die;
    my $cg = contents("$base.cgroup"); chomp $cg;
    my @todo;
    if ($cg =~ m{\A/sys/fs/cgroup/[^\n]+/fab-\Q$att\E\.scope\z} && $cg !~ /\.\./) {
        @todo = split ' ', contents("$cg/cgroup.procs");
    }
    if (!@todo) {
        my $p = contents("$base.pid"); chomp $p;
        die unless $p =~ /^\d+$/ && contents("/proc/$p/environ") =~ /(?:\A|\0)FAB_ATTEMPT_ID=\Q$att\E\0/;
        push @todo, $p;
    }
    my (%seen, %files);
    while (my $p = pop @todo) {
        next if $seen{$p}++;
        my $proc = "/proc/$p";
        for (glob "$proc/task/*/children") { push @todo, split ' ', contents($_) }
        opendir my $dir, "$proc/fd" or do { die if -d $proc; next };
        while (defined(my $n = readdir $dir)) {
            next unless $n =~ /^\d+$/;
            my $fd = "$proc/fd/$n";
            my $path = readlink $fd or do { die if -l $fd; next };
            next unless $path =~ s{^\Q$root\E/}{} || ($alias && $path =~ s{^\Q$alias\E/}{});
            contents("$proc/fdinfo/$n") =~ /^flags:\s+([0-7]+)/m or do { die if -l $fd; next };
            next unless oct($1) & 3;
            my $id = identity($fd);
            $files{$path} = $id if $id && $id eq identity("$root/$path");
        }
    }
    # A simultaneous lifeline stop and explicit cancel must not overwrite the first complete snapshot.
    exit unless %files;
    my $tmp = "$note.$$";
    sysopen(my $out, $tmp, O_WRONLY | O_CREAT | O_EXCL, 0600) or die;
    print $out identity($root), "\0", join(' ', keys %seen), "\0";
    for (keys %files) { print $out "$files{$_}\0$_\0" }
    close $out or die;
    link($tmp, $note) or -e $note or die;
    unlink $tmp;
    exit;
}
my ($root_id, $pids, @files) = split /\0/, contents($note);
die unless $root_id && $root_id eq identity($slot) && $pids && @files && @files % 2 == 0;
for (split ' ', $pids) {
    die unless /^\d+$/;
    my $stat = contents("/proc/$_/stat");
    die if -d "/proc/$_" && $stat !~ /\) Z [^)]*\z/;
}
my @removed;
while (@files) {
    my ($id, $path) = splice @files, 0, 2;
    next if $path =~ m{(?:^|/)(?:\.{0,2})(?:/|$)};
    # Resolve each parent without following links, including a directory swapped after the stop.
    my @parts = split m{/}, $path;
    my $leaf = pop @parts;
    my $dir;
    for my $part ($slot, @parts) {
        my $at = $dir ? '/proc/self/fd/'.fileno($dir)."/$part" : $part;
        sysopen(my $next, $at, O_RDONLY | O_DIRECTORY | O_NOFOLLOW) or do { undef $dir; last };
        $dir = $next;
    }
    next unless $dir;
    my $at = '/proc/self/fd/'.fileno($dir)."/$leaf";
    next if -l $at || !-f $at || identity($at) ne $id;
    unlink $at or die;
    $path =~ s/[^[:print:]]/?/g;
    push @removed, $path;
}
print 'fabd-node: warm target removed ', scalar(@removed), ' interrupted writes: ', join(', ', @removed), "\n";
FAB_WRITES
  return 0
}
