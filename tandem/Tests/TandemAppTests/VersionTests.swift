import Testing
import TandemCore

@Suite struct AppVersionTests {
    @Test func protocolRevisionIsPositive() {
        #expect(TandemCore.protocolVersion >= 1)
    }
}
