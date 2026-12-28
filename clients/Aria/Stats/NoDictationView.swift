import SwiftUI

struct NoDictationView: View {
    var body: some View {
        ContentUnavailableView {
            Label("No Dictation Yet", symbol: .stats)
        } description: {
            Text("Words you dictate from now on are counted here.")
        }
    }
}
