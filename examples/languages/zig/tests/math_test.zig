const std = @import("std");
const math = @import("math");

test "addAndScale combines inputs before scaling" {
    try std.testing.expectEqual(@as(i64, 42), math.addAndScale(2, 5, 6));
}
