import { runExample } from '../Example'

@Entry
@Component
struct Index {
  @State private report: string = ''

  aboutToAppear(): void {
    this.run().catch((error: Error) => { this.report = 'FAIL: runExample threw ' + error.name })
  }

  private async run(): Promise<void> {
    const context = this.getUIContext().getHostContext()
    if (!context) {
      this.report = 'FAIL: Missing host context'
      return
    }
    const observations = await runExample(context.filesDir)
    if (observations.length === 0 || observations.some((line: string) =>
      line.trim().length === 0 || line.includes('\n') || line.includes('\r'))) {
      this.report = 'FAIL: Expected non-empty, single-line observations'
      return
    }
    this.report = observations.join('\n') + '\nPASS'
  }

  build() {
    Column() {
      if (this.report.length > 0) {
        Text(this.report).id('uniffi-report').fontSize(18)
      } else {
        Text('Running SDK checks…')
      }
    }.width('100%').height('100%').padding(20).justifyContent(FlexAlign.Center)
  }
}
