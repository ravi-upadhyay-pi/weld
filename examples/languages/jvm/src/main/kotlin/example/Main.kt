package example

fun main(args: Array<String>) {
    val target = if (args.isNotEmpty()) args[0] else "world"
    println(banner(target))
}
