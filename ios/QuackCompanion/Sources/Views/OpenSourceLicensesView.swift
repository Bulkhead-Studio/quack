// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Guy Dahan

import QuackKit
import SwiftUI

/// In-app open-source license and upstream attribution screen honoring Project Quack's
/// MIT core/iOS boundary, `m0s4ik/home-companion` lineage, MPL-2.0 crates, and SIL OFL fonts.
struct OpenSourceLicensesView: View {
    @Environment(\.quackPalette) private var palette
    @Environment(\.dismiss) private var dismiss

    var embeddedInNavigation: Bool = false

    var body: some View {
        if embeddedInNavigation {
            licensesList
        } else {
            NavigationStack {
                licensesList
                    .toolbar {
                        ToolbarItem(placement: .topBarTrailing) {
                            Button("Done") { dismiss() }
                        }
                    }
            }
        }
    }

    private var licensesList: some View {
        List {
            Section {
                ForEach(OpenSourceAttributionCatalog.items) { item in
                    VStack(alignment: .leading, spacing: 5) {
                        HStack(alignment: .firstTextBaseline) {
                            Text(item.name)
                                .font(QuackFont.headline())
                                .foregroundStyle(palette.inkWhite.color)
                            Spacer(minLength: 8)
                            Text(item.license)
                                .font(QuackFont.caption())
                                .foregroundStyle(palette.butter.color)
                                .padding(.horizontal, 8)
                                .padding(.vertical, 3)
                                .background(palette.raisedBg.color, in: Capsule())
                        }
                        Text(item.authors)
                            .font(QuackFont.caption())
                            .foregroundStyle(palette.idleInk.color)
                        Text(item.role)
                            .font(QuackFont.caption())
                            .foregroundStyle(palette.inkWhite.color.opacity(0.85))
                        if let url = URL(string: item.url) {
                            Link(item.url, destination: url)
                                .font(QuackFont.caption())
                                .foregroundStyle(palette.sky.color)
                        }
                    }
                    .padding(.vertical, 4)
                    .listRowBackground(palette.raisedBg.color.opacity(0.65))
                }
            } header: {
                Text("Open Source Acknowledgements")
            } footer: {
                Text("Quack iOS and quack-agent are MIT-licensed with zero GPL dependencies. The separate Linux ThinkSmart View display firmware honors m0s4ik/home-companion and Slint under GPL-3.0-or-later.")
            }
        }
        .scrollContentBackground(.hidden)
        .background(palette.screenBg.color.ignoresSafeArea())
        .navigationTitle("Open Source")
        .navigationBarTitleDisplayMode(.inline)
    }
}
