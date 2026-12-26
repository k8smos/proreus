# Prints how the kernel answers each io_uring system call. Without
# io_uring_setup there is no ring, and so no way to create a socket through one.
use strict;
use warnings;

# The numbers are the same on all architectures.
my @calls = (
    [io_uring_setup => 425, 1, my $params = "\0" x 120],
    [io_uring_enter => 426, -1, 0, 0, 0, 0, 0],
    [io_uring_register => 427, -1, 0, 0, 0],
);
for (@calls) {
    my ($name, @call) = @$_;
    my $result = syscall($call[0], @call[1 .. $#call]);
    print "$name: ", $result < 0 ? $! : "allowed", "\n";
}
