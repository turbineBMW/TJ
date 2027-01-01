package dev.turbinebmw.tj

import androidx.compose.ui.graphics.vector.PathParser
import org.json.JSONObject
import org.junit.Assert.*
import org.junit.Test

class CardsTest {
    private fun part(type: String, text: String, tone: String = "") = JSONObject().put("type",type).put("tone",tone).put("text",text)
    private fun thread(json: String) = JSONObject(json)

    @Test fun aPreviewKeepsTheEndThatMatters() {
        val lines = (1..40).map { "line $it" }
        assertEquals(lines.take(10) to true,preview(part("text",lines.joinToString("\n"),"dim")))
        assertEquals(lines.takeLast(10) to true,preview(part("text",lines.joinToString("\n"),"dim").put("end",true)))
        assertEquals(listOf("a","b") to false,preview(part("text","a\nb","dim")))
        val (long,cut) = preview(part("command","x".repeat(5000)))
        assertTrue(cut && long.single().length==1200)
        assertTrue(preview(part("diff","+a").put("more",3)).second)
    }

    @Test fun aQuoteNamesTheCallAndItsCommand() {
        val card = JSONObject().put("title","Terminal").put("summary","Check the tree").put("parts",org.json.JSONArray().put(part("command","git status")))
        assertEquals("About your earlier Terminal call (Check the tree):\n```\n$ git status\n```\n",cardQuote(card))
        assertEquals("About your earlier Read call:\n",cardQuote(JSONObject("""{"title":"Read","summary":null,"parts":[]}""")))
    }

    @Test fun clawdShowsWhatAThreadIsUpTo() {
        fun pose(json: String,vararg seen: String) = poseOf(thread(json),seen.toSet())
        assertEquals(Pose.Idle,pose("""{"event":null}"""))
        assertEquals(Pose.Working,pose("""{"busy":true,"event":null}"""))
        // A thread that waits is busy too.
        assertEquals(Pose.Asking,pose("""{"busy":true,"event":{"kind":"question","key":"k"}}""","k"))
        val done = """{"busy":false,"event":{"kind":"finished","key":"k"}}"""
        assertEquals(Pose.Done,pose(done))
        assertEquals("seen on this phone",Pose.Idle,pose(done,"k"))
        assertEquals("seen on the computer",Pose.Idle,pose("""{"unseen":false,"event":{"kind":"stopped","key":"k"}}"""))
        assertEquals(Pose.Stopped,pose("""{"unseen":true,"event":{"kind":"stopped","key":"k"}}"""))
        assertEquals(Pose.Background,pose("""{"background":true,"event":{"kind":"finished","key":"k"}}""","k"))
    }

    @Test fun everyPictureCanBeDrawn() {
        for (pose in Pose.entries) for (frame in pose.frames) {
            assertEquals(pose.name,16,frame.size)
            assertTrue(pose.name,frame.all { it.length==16 })
        }
        for ((name,path) in Lucide.paths) assertTrue(name,PathParser().parsePathString(path).toNodes().isNotEmpty())
    }
}
