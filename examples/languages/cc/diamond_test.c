#include "left.h"
#include "right.h"
#include <assert.h>

int main(void) {
    assert(left_val() + right_val() == 25);
    return 0;
}
