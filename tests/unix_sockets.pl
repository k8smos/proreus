# Prints which Unix sockets, given as paths, a process can connect to, and how.
# One that `socketpair` created already has a peer, but some can get another one.
use strict;
use warnings;
use Socket;

my %types = (datagram => SOCK_DGRAM, seqpacket => SOCK_SEQPACKET, stream => SOCK_STREAM);
for my $path (@ARGV) {
    for my $call ("socket", "socketpair") {
        for my $type (sort keys %types) {
            my ($socket, $peer);
            my $connected = $call eq "socket"
                ? socket($socket, AF_UNIX, $types{$type}, 0)
                : socketpair($socket, $peer, AF_UNIX, $types{$type}, 0);
            $connected &&= connect($socket, pack_sockaddr_un($path));
            print "$path, $call, $type: ", $connected ? "connected" : $!, "\n";
        }
    }
}
