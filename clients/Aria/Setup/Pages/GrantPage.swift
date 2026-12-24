import SwiftUI

struct GrantPage: View {
    let ariaKey: AriaKeyState

    var body: some View {
        if ariaKey == .refused {
            CardRow {
                Text(
                    markdown:
                        "macOS didn’t let Aria hear the Aria key, though access is on. Run `aria doctor` in Terminal to see why."
                )
            }
        } else {
            CardRow(isDivided: true) {
                VStack(alignment: .leading, spacing: 2) {
                    Text("Aria").fontWeight(.medium)
                    Text(detail).foregroundStyle(PaneInk.dim)
                }
            }
            CardRow {
                LabeledContent {
                    if isAllowed {
                        Text("Allowed")
                    } else {
                        ProgressLabel("Waiting")
                    }
                } label: {
                    Text("Privacy & Security > \(ariaKey.privacyPane)").foregroundStyle(PaneInk.dim)
                }
            }
            if !isAllowed {
                CardRow {
                    Text("Setup continues when Aria is turned on.")
                        .setupNote()
                }
            }
        }
    }

    private var isAllowed: Bool { ariaKey == .armed }

    private var detail: String {
        ariaKey == .needsInputMonitoring
            ? "Lets Aria hear the Aria key." : "Lets Aria hear the Aria key and type for you."
    }
}
