using System;
using System.Globalization;
using System.IO;
using System.Speech.AudioFormat;
using System.Speech.Synthesis;

// Generate fixed in-memory test phrases only. No microphone or recognizer.
public class DeskPilotSpeech
{
    public static int Main()
    {
        var zh = CultureInfo.GetCultureInfo("zh-CN");
        var format = new SpeechAudioFormatInfo(16000, AudioBitsPerSample.Sixteen, AudioChannel.Mono);
        using (var synth = new SpeechSynthesizer())
        {
            synth.SelectVoiceByHints(VoiceGender.NotSet, VoiceAge.NotSet, 0, zh);
            foreach (string text in new[] { "点击保存", "向下滚动", "停止" })
            using (var stream = new MemoryStream())
            {
                synth.SetOutputToAudioStream(stream, format);
                synth.Speak(text);
                synth.SetOutputToNull();
                Console.WriteLine(Convert.ToBase64String(stream.ToArray()));
            }
        }
        return 0;
    }
}
