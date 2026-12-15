package uniffi.example

import android.app.Activity
import android.os.Bundle
import android.view.Gravity
import android.widget.TextView
import java.io.File
import kotlinx.coroutines.*

/** Bind a standalone suspending example to an Android Activity. */
class MainActivity : Activity() {
    private val scope = CoroutineScope(SupervisorJob() + Dispatchers.Default)

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        val label = TextView(this).apply {
            text = "Running SDK checks…"
            gravity = Gravity.CENTER
            textSize = 18f
        }
        setContentView(label)
        scope.launch {
            val result = try {
                val lines = runExample(filesDir)
                check(lines.isNotEmpty()) { "Expected at least one observation" }
                (lines + "PASS").joinToString("\n")
            } catch (e: CancellationException) {
                throw e
            } catch (e: Exception) {
                "FAIL: ${e.javaClass.simpleName}"
            }
            runOnUiThread {
                if (isDestroyed || isFinishing) return@runOnUiThread
                label.text = result
                File(filesDir, "report.tmp").apply {
                    writeText(result)
                    check(renameTo(File(filesDir, "report.txt")))
                }
            }
        }
    }

    override fun onDestroy() {
        scope.cancel()
        super.onDestroy()
    }
}
