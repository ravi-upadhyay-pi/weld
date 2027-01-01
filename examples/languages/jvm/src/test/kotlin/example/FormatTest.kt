package example

object FormatTest {
    @JvmStatic
    fun main(args: Array<String>) {
        val actual = banner("Weld")
        check(actual == "[Hello, Weld!]") { "unexpected banner: $actual" }
    }
}
