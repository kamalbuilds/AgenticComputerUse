import Testing
import TandemCore
@testable import TandemVoice

@Suite struct VoiceVersionTests {
    @Test func voiceTracksCoreVersion() {
        #expect(TandemVoice.version == TandemCore.version)
        #expect(!TandemVoice.version.isEmpty)
    }
}
