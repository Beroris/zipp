// The app: three tabs in the system's own tab bar, and the sheets that come up over them.

import SwiftUI
import UIKit

struct ZippApp: App {
    @StateObject private var store = Store.shared

    init() {
        // Geist in the tab bar and anything else UIKit draws for us.
        _ = Geist.loaded
        let label = Geist.font(10.5, 500)
        UITabBarItem.appearance().setTitleTextAttributes([.font: label], for: .normal)
        UITabBarItem.appearance().setTitleTextAttributes([.font: label], for: .selected)
        Store.shared.start()
    }

    var body: some Scene {
        WindowGroup {
            RootView().environmentObject(store)
        }
    }
}

struct RootView: View {
    @EnvironmentObject private var store: Store
    @Environment(\.scenePhase) private var phase
    /// The app has been off screen since it last listened.
    @State private var away = false

    var body: some View {
        TabView(selection: $store.tab) {
            DevicesScreen()
                .tabItem { Label { Text("Devices") } icon: { TabIcon.devices } }
                .tag(0)
            ActivityScreen()
                .tabItem { Label { Text("Activity") } icon: { TabIcon.activity } }
                .tag(1)
            SettingsScreen()
                .tabItem { Label { Text("Settings") } icon: { TabIcon.settings } }
                .tag(2)
        }
        .tint(Color.zText)
        .sheet(item: $store.sheet, onDismiss: { store.showNext() }) { sheet in
            Group {
                switch sheet {
                case .send(let target): SendSheet(target: target)
                case .add: AddDeviceSheet()
                case .request(let request): RequestSheet(request: request)
                case .arrival(let id): ArrivalSheet(id: id)
                case .found(let found): FoundSheet(found: found)
                }
            }
            .environmentObject(store)
        }
        .overlay(alignment: .bottom) { ToastView() }
        .onOpenURL { store.open(text: $0.absoluteString) }
        .onChange(of: phase) { _, now in
            // Only after being off screen: starting already listens, and listening afresh a
            // moment later makes other devices lose sight of this one.
            if now == .background {
                away = true
            } else if now == .active, away {
                away = false
                store.wake()
            }
        }
    }
}

/// A screen: Zipp's background, a large title that scrolls with the page, and its groups.
struct Screen<Trailing: View, Content: View>: View {
    let title: String
    @ViewBuilder var trailing: Trailing
    @ViewBuilder var content: Content

    var body: some View {
        ScrollView {
            VStack(alignment: .leading, spacing: 0) {
                HStack(alignment: .center) {
                    Text(title)
                        .font(.geist(32, 650, relativeTo: .largeTitle))
                        .tracking(-1.1)
                        .foregroundStyle(Color.zText)
                        .accessibilityAddTraits(.isHeader)
                    Spacer()
                    trailing
                }
                .padding(.horizontal, 20)
                .padding(.top, 14)
                content
            }
            .padding(.bottom, 28)
            .frame(maxWidth: 640)
            .frame(maxWidth: .infinity)
        }
        .background(Color.zBackground.ignoresSafeArea())
        // There's no bar at the top, so the page would scroll through the clock.
        .overlay(alignment: .top) { Color.zBackground.ignoresSafeArea(edges: .top).frame(height: 0) }
    }
}
