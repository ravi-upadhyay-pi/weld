package example;

public final class Main {
    private Main() {}

    public static void main(String[] args) {
        String target = args.length > 0 ? args[0] : "world";
        System.out.println(Greeter.greet(target));
    }
}
