package example;

public final class GreeterTest {
    private GreeterTest() {}

    public static void main(String[] args) {
        String actual = Greeter.greet("Weld");
        assert actual.equals("Hello, Weld!") : "unexpected greeting: " + actual;
    }
}
