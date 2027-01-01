const std = @import("std");
const math = @import("math");

pub fn main() !void {
    const result = math.addAndScale(2, 5, 6);
    var buf: [64]u8 = undefined;
    const text = try std.fmt.bufPrint(&buf, "{d}\n", .{result});
    try std.io.getStdOut().writeAll(text);
}
