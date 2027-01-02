using System.Windows;
using System.Windows.Automation;
using System.Windows.Controls;
using System.Windows.Input;
using System.Windows.Media;
using Gosub.Beacon.Windows.Interop;

namespace Gosub.Beacon.Windows;

/// <summary>
/// The question before a name goes to the system's DNS, as a strip above the page. Not a
/// dialog: it is about the whole window and not one tab, and browsing goes on under it.
/// Says what the browser says, and is collapsed when no question is out.
/// </summary>
internal sealed class DnsQuestionBar : UserControl
{
    private static readonly Brush NormalFill = new SolidColorBrush(Color.FromRgb(0xF6, 0xF6, 0xF6));
    private static readonly Brush NormalLine = new SolidColorBrush(Color.FromRgb(0xDD, 0xDD, 0xDD));
    private static readonly Brush WarningFill = new SolidColorBrush(Color.FromRgb(0xFD, 0xEF, 0xD5));
    private static readonly Brush WarningLine = new SolidColorBrush(Color.FromRgb(0xE0, 0x8A, 0x00));

    private readonly Border _frame = new() { BorderThickness = new Thickness(0, 0, 0, 1), Padding = new Thickness(12, 8, 12, 8) };

    private readonly TextBlock _icon = new()
    {
        Text = "\u26A0",
        Foreground = WarningLine,
        FontSize = 14,
        Margin = new Thickness(0, 0, 8, 0),
    };

    private readonly TextBlock _heading = new() { FontWeight = FontWeights.SemiBold, TextWrapping = TextWrapping.Wrap };
    private readonly TextBlock _text = new() { TextWrapping = TextWrapping.Wrap, Margin = new Thickness(0, 4, 0, 6) };

    private BeaconBrowser? _browser;

    /// <summary>The id of the question drawn, so an answer is for what was read.</summary>
    private ulong _question;

    public DnsQuestionBar()
    {
        Visibility = Visibility.Collapsed;
        // As a toolbar: a click on a button leaves the keyboard with the page or the address
        // bar, so a space typed there does not answer the next question.
        FocusManager.SetIsFocusScope(this, true);
    }

    public void Attach(BeaconBrowser browser)
    {
        _browser = browser;

        var close = MakeButton("×", BeaconNative.DnsChoice.Close);
        var closeLabel = browser.DnsChoiceLabel(BeaconNative.DnsChoice.Close);
        close.ToolTip = closeLabel;
        AutomationProperties.SetName(close, closeLabel);
        close.BorderThickness = new Thickness(0);
        close.Background = Brushes.Transparent;
        close.VerticalAlignment = VerticalAlignment.Top;

        var top = new DockPanel();
        DockPanel.SetDock(_icon, Dock.Left);
        DockPanel.SetDock(close, Dock.Right);
        top.Children.Add(_icon);
        top.Children.Add(close);
        top.Children.Add(_heading);

        var buttons = new WrapPanel { HorizontalAlignment = HorizontalAlignment.Right };
        foreach (var choice in new[]
                 {
                     BeaconNative.DnsChoice.Deny,
                     BeaconNative.DnsChoice.AllowName,
                     BeaconNative.DnsChoice.AllowAll,
                 })
        {
            var button = MakeButton(browser.DnsChoiceLabel(choice), choice);
            button.Margin = new Thickness(6, 0, 0, 0);
            buttons.Children.Add(button);
        }

        var rows = new StackPanel();
        rows.Children.Add(top);
        rows.Children.Add(_text);
        rows.Children.Add(buttons);
        _frame.Child = rows;
        Content = _frame;
    }

    private Button MakeButton(string content, BeaconNative.DnsChoice choice)
    {
        var button = new Button { Content = content, Padding = new Thickness(8, 2, 8, 2) };
        button.Click += (_, _) =>
        {
            _browser?.AnswerDnsQuestion(_question, choice);
            Refresh();
        };
        return button;
    }

    /// <summary>Draw the question the browser has out, or collapse.</summary>
    public void Refresh()
    {
        if (_browser?.ReadDnsQuestion() is not { } question)
        {
            _question = 0;
            Visibility = Visibility.Collapsed;
            return;
        }

        _question = question.Id;
        _heading.Text = question.Heading;
        _text.Text = question.Text;
        _icon.Visibility = question.IsWarning ? Visibility.Visible : Visibility.Collapsed;
        _frame.Background = question.IsWarning ? WarningFill : NormalFill;
        _frame.BorderBrush = question.IsWarning ? WarningLine : NormalLine;
        Visibility = Visibility.Visible;
    }
}
