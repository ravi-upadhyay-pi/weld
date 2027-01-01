#include <assert.h>

int part_a(void);
int part_b(void);

int main(void) {
    assert(part_a() + part_b() == 30);
    return 0;
}
