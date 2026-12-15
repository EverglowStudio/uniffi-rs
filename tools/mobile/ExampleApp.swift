import SwiftUI

private enum ExampleError: Error { case noObservations }

@main
struct ExampleApp: App {
    @State private var report = "Running SDK checks…"

    var body: some Scene {
        WindowGroup {
            Text(report)
                .multilineTextAlignment(.center)
                .padding()
                .task {
                    let directory = URL.documentsDirectory
                    do {
                        let lines = try await runExample(in: directory)
                        guard !lines.isEmpty else { throw ExampleError.noObservations }
                        report = (lines + ["PASS"]).joined(separator: "\n")
                    } catch {
                        report = "FAIL: \(type(of: error))"
                    }
                    let file = directory.appending(path: "report.txt")
                    do {
                        try Data(report.utf8).write(to: file, options: .atomic)
                    } catch {
                        report = "FAIL: Unable to write the example result"
                    }
                }
        }
    }
}
