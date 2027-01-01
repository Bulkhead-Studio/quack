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
                    NavigationLink {
                        AttributionReader(item: item)
                    } label: {
                        VStack(alignment: .leading, spacing: 4) {
                            Text(item.name)
                                .font(QuackFont.body())
                                .foregroundStyle(palette.inkWhite.color)
                            Text(item.license)
                                .font(QuackFont.caption())
                                .foregroundStyle(palette.idleInk.color)
                        }
                        .padding(.vertical, 6)
                    }
                    .listRowBackground(palette.panel.color)
                }
            } header: {
                Text("Open Source Acknowledgements")
            } footer: {
                Text("Quack iOS and quack-agent are MIT-licensed with zero GPL dependencies. The separate Linux ThinkSmart View display firmware honors m0s4ik/home-companion and Slint under GPL-3.0-or-later.")
            }
        }
        .scrollContentBackground(.hidden)
        .quackReadingColumn()
        .background(palette.screenBg.color.ignoresSafeArea())
        .navigationTitle("Open Source")
        .navigationBarTitleDisplayMode(.inline)
    }
}

private struct AttributionReader: View {
    @Environment(\.quackPalette) private var palette
    let item: OpenSourceAttributionItem

    private var documents: [String] {
        switch item.id {
        case "quack-ios-core": ["LICENSE-MIT"]
        case "fonts": ["DM-Sans-LICENSE.txt", "Heebo-LICENSE.txt"]
        default: []
        }
    }

    var body: some View {
        ScrollView {
            VStack(alignment: .leading, spacing: 16) {
                Text(item.name).font(QuackFont.title())
                Text(item.authors).foregroundStyle(palette.idleInk.color)
                Text(item.role)
                Text(item.license).font(QuackFont.headline())
                ForEach(documents, id: \.self) { name in
                    if let file = Bundle.main.url(forResource: name, withExtension: nil),
                       let notice = try? String(contentsOf: file, encoding: .utf8) {
                        Divider()
                        Text(verbatim: notice)
                            .font(QuackFont.body())
                            .lineSpacing(4)
                    }
                }
                if let url = URL(string: item.url) {
                    Link(destination: url) {
                        Label("Project website", systemImage: "arrow.up.right.square")
                            .frame(minHeight: 44)
                    }
                }
            }
            .textSelection(.enabled)
            .frame(maxWidth: 600, alignment: .leading)
            .padding(20)
        }
        .background(palette.screenBg.color.ignoresSafeArea())
        .navigationTitle("Acknowledgments")
        .navigationBarTitleDisplayMode(.inline)
    }
}
